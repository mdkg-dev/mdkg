//! The completion gate and settlement check that the node recording
//! engine runs inside the settling transaction.

use mdkg_coord_sqlite::entries::{self, EntryError, Env};
use mdkg_coord_sqlite::{Store, ledger::NodeLink};
use mdkg_format::Code;
use mdkg_graph::{GraphError, IndexNode};
use serde_json::Value;

use crate::entries::entry_failure;
use crate::entries::env::{Inputs, RepoEnv};
use crate::entries::gate::{gate_failed, requirement_keys};
use crate::git_env::git_error;
use crate::leases::repo::Repo;

/// The settling transaction's check.
pub trait SettleCheck {
    /// Before the transaction opens, at the commit just made: reads what
    /// [`SettleCheck::check`] will, so the check, which runs holding the
    /// coordinator's write lock, spawns no git for it. Its answer is dropped;
    /// only the check decides.
    fn warm(&mut self, store: &Store, at: &str);

    /// Run in the mark's transaction before it commits: the commit made
    /// (`at`) and the changeset the mark settles. `Ok(false)` refuses,
    /// rolling the changeset and the mark back.
    fn check(
        &mut self,
        tx: &rusqlite::Connection,
        at: &str,
        changeset: Option<&str>,
    ) -> Result<bool, mdkg_coord_sqlite::StoreError>;
}

/// `done`'s gate and settle: the node, its
/// requirements and the env its git reads go through. The gate reads only
/// commits, trees and blobs, so the env takes no graph lock
/// ([`RepoEnv::git_only`]): a graph writer holding the writers' lock can
/// run `done` without waiting on itself. The g-writers
/// lanes settle through [`Settling::settle`], which calls
/// [`entries::settle::settle_in`] inside the settling transaction, and nothing
/// else stands in for it.
pub struct Settling<'a> {
    /// The env and node, or none for a node without a UUID (a format
    /// 0.6 graph's), which has no ledger and settles as in 0.7.0.
    ledger: Option<(RepoEnv<'a>, NodeLink)>,
    repo: &'a Repo,
    requirements: Vec<entries::RequirementKey>,
    /// The node file's path from the repository's top; none for a local
    /// node, whose file is in no tree.
    node_path: Option<String>,
    actor: String,
    reason: Option<&'a str>,
    /// Why the settling transaction refused, for `done` to report.
    refused: Option<entries::settle::SettleError>,
    /// The commit a git-work settle checked, which stays on the branch
    /// when the settle refuses.
    committed: Option<String>,
    /// The task's merged head, which the gate judges instead of the
    /// commit being settled (`done --at`; [`judged_head`]): none judges
    /// that commit, as before.
    head: Option<String>,
    /// [`Judged::straight`], for the pre-check's refusal to name.
    straight: Option<(String, bool)>,
    /// The caller's debug-only write fault ([`Inputs::fail_after`]):
    /// `settle` refuses the settle, and `unsettled` evaluates its gate
    /// but drops its record, as an earlier build's done left it.
    fail_after: Option<String>,
}

impl std::fmt::Debug for Settling<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settling")
            .field("requirements", &self.requirements)
            .field("node_path", &self.node_path)
            .field("head", &self.head)
            .finish_non_exhaustive()
    }
}

impl<'a> Settling<'a> {
    pub fn new(
        repo: &'a Repo,
        inputs: &'a Inputs<'a>,
        node: &IndexNode,
        actor: &str,
    ) -> Result<Self, GraphError> {
        let ledger = match NodeLink::of(&node.id) {
            Ok(link) => Some((RepoEnv::git_only(repo, inputs)?, link)),
            Err(_) => None,
        };
        let node_path = repo
            .store_scope(&node.path)
            .is_none()
            .then(|| format!("{}{}", repo.prefix, node.path));
        Ok(Self {
            ledger,
            repo,
            requirements: requirement_keys(&node.body),
            node_path,
            actor: actor.to_string(),
            reason: None,
            refused: None,
            committed: None,
            head: None,
            straight: None,
            fail_after: inputs.fail_after.clone(),
        })
    }

    /// Judge the gate at `head`, a commit [`judged_head`] checked, rather
    /// than at the commit each step reads; none keeps that commit.
    pub fn judged_at(mut self, head: Option<String>) -> Self {
        self.head = head;
        self
    }

    /// Record the caller's reason if the transaction settles the node.
    pub(crate) fn reason(mut self, reason: Option<&'a str>) -> Self {
        self.reason = reason;
        self
    }

    /// A reviewed head that reached HEAD with no merge, for a refused
    /// pre-check to name ([`Judged::straight`]).
    pub fn straight(mut self, head: Option<(String, bool)>) -> Self {
        self.straight = head;
        self
    }

    /// Where the gate is judged for a step that reads `at`.
    fn gate_at<'s>(&'s self, at: &'s str) -> &'s str {
        self.head.as_deref().unwrap_or(at)
    }

    /// Step 2, the pre-check, in one read at this checkout's HEAD: a
    /// failing gate refuses here, with nothing written. It only saves
    /// work; the settle evaluates the gate again. A HEAD that can't be
    /// read fails only a node whose gate reads git.
    pub fn precheck(&self, store: &Store) -> Result<(), GraphError> {
        if self.ledger.is_none() {
            return Ok(());
        }
        let at = mdkg_git::commit_of(&self.repo.top, "HEAD").unwrap_or_default();
        self.precheck_at(store, &at)
    }

    /// The node file `text` with its `# Ledger` section, for git work's
    /// `done` to commit with `status: done`: every entry and requirement as
    /// the store holds them now, `upto` this read's `S`. `None` for a node
    /// without a UUID, a local node, or a node with no ledger, as in 0.7.0. A
    /// file that can't take a section the strip removes again
    /// ([`entries::section::with_ledger_section`]) gets none, with a warning:
    /// the section is display only, and the ledger settles all the same.
    pub fn ledger_text(
        &self,
        store: &Store,
        text: &str,
    ) -> Result<(Option<String>, Option<mdkg_format::Diagnostic>), GraphError> {
        let Some((_, link)) = &self.ledger else {
            return Ok((None, None));
        };
        if self.node_path.is_none() {
            return Ok((None, None));
        }
        let Some(section) = store
            .ledger_section(link, &self.requirements)
            .map_err(entry_failure)?
        else {
            return Ok((None, None));
        };
        // No new section: an earlier one of the writer's goes too, so an
        // out-of-date ledger never stays in the body.
        let unwritten = |why: &str| {
            let old = entries::section::without_ledger_section(text.as_bytes())
                .and_then(|b| String::from_utf8(b).ok());
            let removed = if old.is_some() {
                "; its earlier section was removed"
            } else {
                ""
            };
            let warning = mdkg_format::Diagnostic::warning(
                Code::EntryLedgerUnwritten,
                format!("{} got no # Ledger section: {why}{removed}", link.id),
            )
            .with_hint(format!(
                "the ledger settles all the same; `{} entry list` shows it",
                mdkg_format::program::BIN
            ));
            (old, Some(warning))
        };
        let Some(t) = entries::section::with_ledger_section(text.as_bytes(), &section)
            .and_then(|b| String::from_utf8(b).ok())
        else {
            return Ok(unwritten(
                "its file can't take one that compares equal without it (an unclosed fence, \
                 another `# Ledger` heading, or no final newline)",
            ));
        };
        // A file over the graph's per-file limit fails every index read, so
        // the section never pushes one over.
        let limit = mdkg_graph::config::load(&self.repo.root)?
            .limits
            .max_file_bytes;
        if t.len() as u64 > limit {
            return Ok(unwritten(&format!(
                "with it the file would be over index.limits.max_file_bytes ({limit})"
            )));
        }
        Ok((Some(t), None))
    }

    /// The pre-check at `at`, a commit the caller already pinned
    /// (`already_done`'s HEAD).
    pub fn precheck_at(&self, store: &Store, at: &str) -> Result<(), GraphError> {
        let Some((env, link)) = &self.ledger else {
            return Ok(());
        };
        let gate = store
            .entry_gate(&link.uuid, &self.requirements, self.gate_at(at), env)
            .map_err(entry_failure)?;
        if gate.ok() {
            return Ok(());
        }
        let mut e = gate_failed(link, &gate, None);
        if let Some(h) = &self.head {
            e.diagnostic.message.push_str(&format!(
                " (judged at {}, where the task's head was merged)",
                &h[..h.len().min(12)]
            ));
        }
        if let Some((h, forwarded)) = &self.straight {
            let h = &h[..h.len().min(12)];
            // A fast-forward is judged from its walk's main base; only one no
            // such walk bounds is no landing.
            let unbounded = gate.failures.iter().any(|f| {
                f.data["uncovered"]
                    .as_array()
                    .is_some_and(|u| u.iter().any(|u| u["why"] == "linear_landing"))
            });
            let named = if *forwarded && unbounded {
                format!(
                    "the reviewed head {h} reached HEAD with no merge, which is no landing \
                     (`linear_landing`): land the reviewed head with a merge (`--no-ff`)"
                )
            } else if *forwarded {
                format!(
                    "the reviewed head {h} reached HEAD by a fast-forward, judged from its \
                     walk's main base"
                )
            } else {
                format!("the commits after the reviewed head {h} need a review")
            };
            let d = &mut e.diagnostic;
            d.hint = Some(match d.hint.take() {
                Some(old) => format!("{named}; {old}"),
                None => named,
            });
        }
        Err(e)
    }

    /// The settling transaction's check in git work: the gate at `at`,
    /// the commit just made, and the `ledger.settle` record for the
    /// changeset the mark settles, whose `revision` is the node file's
    /// text at `at` ([`entries::section::node_revision_text`]). `false` refuses,
    /// which rolls the transaction back.
    pub fn settle_git(
        &mut self,
        tx: &rusqlite::Connection,
        at: &str,
        changeset: Option<&str>,
    ) -> Result<bool, mdkg_coord_sqlite::StoreError> {
        if self.ledger.is_none() {
            return Ok(true);
        }
        self.committed = Some(at.to_string());
        let bytes = match self.bytes_at(at) {
            Ok(r) => r,
            Err(e) => {
                self.refused = Some(entries::settle::SettleError::Entry(e));
                return Ok(false);
            }
        };
        self.settle(tx, at, &bytes, changeset)
    }

    /// The same in local work, `complete_local`'s transaction: the node
    /// file as written, `bytes`, at this checkout's HEAD.
    pub fn settle_local(
        &mut self,
        tx: &rusqlite::Connection,
        bytes: &[u8],
    ) -> Result<bool, mdkg_coord_sqlite::StoreError> {
        if self.ledger.is_none() {
            return Ok(true);
        }
        let at = mdkg_git::commit_of(&self.repo.top, "HEAD").unwrap_or_default();
        self.settle(tx, &at, bytes, None)
    }

    fn settle(
        &mut self,
        tx: &rusqlite::Connection,
        at: &str,
        bytes: &[u8],
        changeset: Option<&str>,
    ) -> Result<bool, mdkg_coord_sqlite::StoreError> {
        let Some((env, link)) = &self.ledger else {
            return Ok(true);
        };
        // Recovery tests can inject a refusal after the node is written
        // without changing its requirements. Only debug builds allow this.
        if cfg!(debug_assertions) && self.fail_after.as_deref() == Some("settle") {
            self.refused = Some(entries::settle::SettleError::Entry(EntryError::Git(
                "the settle was refused (injected)".into(),
            )));
            return Ok(false);
        }
        // A done as an earlier build made it, with no settle record, for the
        // test of `already_done` settling a legacy mark: debug builds only.
        // The gate is still evaluated, as the settle would, and only the
        // record is rolled back, so the injection never passes a done whose
        // gate fails.
        let unsettled = cfg!(debug_assertions) && self.fail_after.as_deref() == Some("unsettled");
        // Judge the same bytes the receipt identifies, including local
        // work and recovery where the precheck may have read another copy.
        let body = match requirement_body(bytes, &link.id) {
            Ok(body) => body,
            Err(e) => {
                self.refused = Some(entries::settle::SettleError::Entry(e));
                return Ok(false);
            }
        };
        let settle = entries::settle::Settle {
            node: link,
            requirements: &requirement_keys(body),
            at: self.gate_at(at),
            revision: &revision(bytes),
            changeset,
            reason: self.reason,
        };
        if unsettled {
            tx.execute_batch("SAVEPOINT injected_unsettled")?;
        }
        let settled = entries::settle::settle_in(tx, &self.actor, &settle, env);
        if unsettled {
            tx.execute_batch("ROLLBACK TO injected_unsettled; RELEASE injected_unsettled")?;
        }
        match settled {
            Ok(_) => Ok(true),
            Err(e) => {
                self.refused = Some(e);
                Ok(false)
            }
        }
    }

    /// Whether the node has a ledger and no `ledger.settle` record holds
    /// its file's revision at `at`: a done commit whose settle refused, or
    /// never ran, which `done`'s rerun settles.
    pub fn unsettled_at(&self, store: &Store, at: &str) -> Result<bool, GraphError> {
        let Some((_, link)) = &self.ledger else {
            return Ok(false);
        };
        let revision = revision(&self.bytes_at(at).map_err(entry_failure)?);
        let settles = store.ledger_settles(link).map_err(entry_failure)?;
        Ok(!settles
            .iter()
            .any(|r| r.get("revision").and_then(Value::as_str) == Some(revision.as_str())))
    }

    /// The node file's bytes at `at`.
    fn bytes_at(&self, at: &str) -> Result<Vec<u8>, EntryError> {
        let path = self
            .node_path
            .as_deref()
            .ok_or_else(|| git_error("a local node has no file in git"))?;
        let Some((env, _)) = &self.ledger else {
            return Err(git_error("a node without a UUID has no ledger"));
        };
        let entry = env
            .tree_entry(at, path)?
            .ok_or_else(|| git_error(format!("{at} holds no node file")))?;
        let oid = entry
            .split('\t')
            .next()
            .and_then(|head| head.split(' ').nth(2))
            .ok_or_else(|| git_error("can't read the node file's tree entry"))?;
        env.blob(oid)
    }

    /// Fills the env's git answers for a settle at `at` before its
    /// transaction opens: the node file's revision there and the gate.
    fn warm_at(&self, store: &Store, at: &str) {
        let Some((env, link)) = &self.ledger else {
            return;
        };
        if self.node_path.is_some() {
            let _ = self.bytes_at(at);
        }
        let _ = store.entry_gate(&link.uuid, &self.requirements, self.gate_at(at), env);
    }

    /// Why the settle refused, as `done` reports it: `entry.gate_failed`
    /// (exit 5) for a failing gate, saying so when its commit stays on
    /// the branch unsettled.
    pub fn refusal(&mut self) -> Option<GraphError> {
        let committed = self.committed.clone();
        let link = self.ledger.as_ref().map(|(_, l)| l.clone())?;
        self.refused.take().map(|e| match e {
            entries::settle::SettleError::Gate(g) => gate_failed(&link, &g, committed.as_deref()),
            entries::settle::SettleError::Entry(e) => entry_failure(e),
        })
    }
}

fn requirement_body<'a>(bytes: &'a [u8], id: &str) -> Result<&'a str, EntryError> {
    let text = std::str::from_utf8(bytes).map_err(git_error)?;
    let bounds = mdkg_format::frontmatter::source_bounds(text, id).map_err(git_error)?;
    Ok(&text[bounds.body_start..])
}

pub(super) fn revision(bytes: &[u8]) -> String {
    mdkg_format::Digest::of_bytes(&entries::section::node_revision_text(bytes)).to_string()
}

impl SettleCheck for Settling<'_> {
    fn warm(&mut self, store: &Store, at: &str) {
        self.warm_at(store, at);
    }

    fn check(
        &mut self,
        tx: &rusqlite::Connection,
        at: &str,
        changeset: Option<&str>,
    ) -> Result<bool, mdkg_coord_sqlite::StoreError> {
        self.settle_git(tx, at, changeset)
    }
}
