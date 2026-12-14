//! Operations on one repository, using its own graph authority and coordinator.
use super::*;
use crate::GraphRef as _;
use crate::leases::{engine::ReleaseTarget, inputs::Inputs, repo::Repo};
use crate::mail::{self, To};
use crate::record::new::{NewData, NewRequest};
use mdkg_coord_sqlite::{
    Store,
    entries::{Class, Env},
};
use mdkg_session::install::worktree;
use state::{Row, Summary};

#[derive(Clone, Copy)]
pub(super) enum Access {
    Read,
    Write,
}

pub(super) struct Destination {
    pub repo: PathBuf,
    pub name: String,
    pub state: PathBuf,
    checkout: PathBuf,
    registered: bool,
}

fn data<T>(r: Report<T>) -> Result<T, GraphError> {
    if let Some(kind) = r.failure {
        let diagnostic = r
            .diagnostics
            .into_iter()
            .find(|d| d.severity == mdkg_format::Severity::Error)
            .ok_or_else(|| invalid("missing failure diagnostic"))?;
        return Err(GraphError::new(kind, diagnostic));
    }
    r.data
        .ok_or_else(|| invalid("missing kernel operation result"))
}

impl Destination {
    pub fn open(path: &Path) -> Result<Self, GraphError> {
        let input = fs::canonicalize(path).map_err(|e| read_error(path, e))?;
        let layout = mdkg_git::checked_worktree(&input).map_err(|e| read_error(&input, e))?;
        if layout.top != input {
            return Err(io(&input, "expected a repository root"));
        }
        let repo = mdkg_git::worktrees(&input)
            .map_err(|e| read_error(&input, e))?
            .into_iter()
            .next()
            .unwrap_or_else(|| input.clone());
        let name = repo
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| io(&repo, "repository needs a UTF-8 basename"))?
            .to_owned();
        let registered = if crate::config::ref_mode_root(&input)?.is_none() {
            worktree::registered_graph_checkout(&input).map_err(|e| e.into_graph_error())?
        } else {
            None
        };
        let checkout = registered.clone().unwrap_or_else(|| repo.clone());
        Ok(Self {
            repo,
            name,
            checkout,
            registered: registered.is_some(),
            state: layout.common.join("mdkg/handovers"),
        })
    }

    pub fn with_call<T>(
        &self,
        parent: &Call,
        access: Access,
        f: impl FnOnce(&Call) -> Result<T, GraphError>,
    ) -> Result<T, GraphError> {
        let kernel = crate::Kernel::related(parent);
        let mut inputs = parent.inputs.clone();
        inputs.after_open = true;
        // Reads bind the committed tip and use query-only SQLite handles.
        // An explicit read-only policy also forbids creating WAL side files.
        let reading = matches!(access, Access::Read);
        let graph = kernel.open_for(
            &self.checkout,
            parent.graph()?.options,
            parent
                .row(if reading {
                    "session.orient"
                } else {
                    "session.handover"
                })
                .expect("registered handover operations"),
            &inputs,
        )?;
        let _binding = if reading {
            graph.bind_tip_files_with(&inputs)?
        } else {
            graph.bind_call_files(&inputs, parent.transport(), &mut Vec::new())?
        };
        let caller = parent
            .caller()
            .ok_or_else(|| invalid("handover requires an identified local caller"))?;
        let child = graph.call_via_with(
            caller.clone(),
            parent.actor().map(str::to_owned),
            parent.transport(),
            None,
            inputs,
        )?;
        let result = child.inputs.scope(|| child.switch().guarded(|| f(&child)));
        if let Some(warning) = crate::call::side_file_warnings(child.switch()).first() {
            return Err(GraphError::failure(warning.code, warning.message.clone()));
        }
        result
    }

    pub fn pin(&self) -> Result<Option<Pin>, GraphError> {
        state::read(&self.state.join("pin.json"))
    }
    pub fn publish_pin(
        &self,
        pin: &Pin,
        prior: Option<&str>,
        before_sync: impl FnOnce() -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        let path = self.state.join("pin.json");
        let before = self.pin()?;
        if let Some(saved) = &before
            && saved.request_id == pin.request_id
            && saved.checkpoint == pin.checkpoint
            && saved.recipient == pin.recipient
        {
            // A process can stop between the rename and the barrier.
            before_sync()?;
            return state::sync_directory(&self.state);
        }
        if before.as_ref().map(|p| p.checkpoint.as_str()) != prior {
            return Err(io(&path, "handover pin changed"));
        }
        let bytes = serde_json::to_vec(pin).map_err(|e| io(&path, e))?;
        let backup = before.is_some().then(|| {
            self.state
                .join(format!(".pin-{}.tmp", mdkg_format::Uuid7::now()))
        });
        if let Some(backup) = &backup {
            fs::hard_link(&path, backup).map_err(|e| io(backup, e))?;
        }
        let mut renamed = false;
        let result = state::sync_directory(&self.state).and_then(|()| {
            // This barrier also covers a snapshot left after a previous
            // attempt stopped following its rename.
            crate::record::edits::atomic_write_with_sync(&path, &bytes, |dir| {
                renamed = true;
                before_sync().map_err(|e| std::io::Error::other(e.diagnostic.message))?;
                mdkg_format::fs::sync_dir_on_unix(dir)
            })
            .map_err(|e| io(&path, e))
        });
        if let Err(error) = result.as_ref()
            && renamed
        {
            let restored = match &backup {
                Some(backup) => fs::rename(backup, &path),
                None => fs::remove_file(&path),
            };
            restored.map_err(|e| {
                let source = backup.as_deref().unwrap_or(&path).display();
                io(
                    &path,
                    format!("{error}; pin rollback using {source} failed: {e}"),
                )
            })?;
            state::sync_directory(&self.state)
                .map_err(|e| io(&path, format!("{error}; syncing pin rollback failed: {e}")))?;
        }
        if let Some(backup) = &backup {
            fs::remove_file(backup).ok();
        }
        result
    }
    pub fn snapshot(&self, id: &str) -> PathBuf {
        self.state
            .join(format!("pack-{}.md", Digest::of_bytes(id.as_bytes()).hex()))
    }
    pub fn read_snapshot(&self, id: &str) -> Result<String, GraphError> {
        let path = self.snapshot(id);
        fs::read_to_string(&path).map_err(|e| read_error(&path, e))
    }

    /// Runs `read` on this repository's coordinator, read-only: an idle
    /// WAL store is read on a locked immutable connection and gains no
    /// `-wal` or `-shm` (B3). `Ok(None)` when there's no store. `read` may
    /// run more than once on contention.
    fn read_store<T>(
        &self,
        call: &Call,
        read: impl FnMut(&mut Store) -> Result<T, GraphError>,
    ) -> Result<Option<T>, GraphError> {
        let path = call.graph()?.store()?;
        crate::store::unreachable_store(path)?;
        call.read_store_at(path, None, read)
    }

    /// The live `role:orchestrator` lease's holder and id.
    fn role(store: &Store, now: u64) -> Result<Option<(String, String)>, GraphError> {
        let state = store.coordinator().map_err(crate::store::store_error)?;
        Ok(state
            .leases()
            .find(|l| {
                l.confirmed
                    && l.status == mdkg_coord::Status::Active
                    && l.deadline > now
                    && l.scope.as_str() == "role:orchestrator"
            })
            .map(|l| (l.owner.clone(), l.id.to_string())))
    }

    pub fn validate_checkout(&self) -> Result<(), GraphError> {
        if self.registered
            && let Some(state) =
                worktree::repair_status(&self.checkout).map_err(|e| e.into_graph_error())?
        {
            let hint = state.hint();
            return Err(io(&self.checkout, state.reason).with_hint(hint));
        }
        Ok(())
    }

    pub fn validate(
        &self,
        call: &Call,
        recipient: &str,
        roleless: bool,
        old: Option<&Row>,
    ) -> Result<Option<String>, GraphError> {
        if let Some(row) = old
            && (row.released || row.result.message_id.is_some())
        {
            return Ok(row.result.role_lease.clone());
        }
        let actor = call.actor().ok_or_else(|| invalid("sender missing"))?;
        let repo = Repo::open(
            &self.checkout,
            call.inputs.git_config_files.as_deref(),
            None,
        )?;
        let to = To::Mailboxes(vec![recipient.to_owned()]);
        let agents = mail::sending::recipient_agents(&repo, &to)?;
        let read = self.read_store(call, |store| {
            mail::check_recipients(
                &to,
                actor,
                agents.as_ref(),
                store,
                &repo.committed_config()?,
                call.now_ms(),
            )?;
            Self::role(store, call.now_ms())
        })?;
        let role = match read {
            Some(role) => role,
            None => {
                if let Some(agents) = &agents
                    && mail::unknown_recipient(&repo.committed_config()?)?
                        == mail::UnknownRecipient::Refuse
                    && !agents.defined.contains(recipient)
                    && !agents.reports_to.contains(recipient)
                {
                    return Err(invalid(
                        "unknown recipient in repository without mail history",
                    ));
                }
                None
            }
        };
        if roleless {
            if role.is_some() {
                return Err(invalid(
                    "roleless handover requires a vacant orchestrator role",
                ));
            }
            // The authority check reads only the graph (definitions and
            // turns); a store open here is refused rather than kept as a
            // handle, which on an idle store would create its side files.
            let open = || {
                Err(GraphError::usage(
                    Code::StoreReadOnly,
                    "a roleless handover's authority check reads only the graph",
                ))
            };
            let inputs = crate::entries::ops::inputs(call, &open);
            let env = crate::entries::env::RepoEnv::preview(&repo, &inputs)?;
            let (class, subordinates) = env
                .definitions(actor)
                .map_err(crate::entries::entry_failure)?
                .unwrap_or((Class::Other, Vec::new()));
            if !mdkg_coord_sqlite::wave_receipt::recording_class(class, !subordinates.is_empty())
                || env.in_turn(actor).map_err(crate::entries::entry_failure)?
            {
                return Err(invalid(
                    "roleless handover requires coordinator authority outside an agent turn",
                ));
            }
            return Ok(None);
        }
        let Some((owner, id)) = role else {
            return Err(invalid("role:orchestrator has no live holder"));
        };
        if owner != actor || old.is_some_and(|row| row.result.role_lease.as_ref() != Some(&id)) {
            return Err(invalid(
                "role:orchestrator is not held by the outgoing actor under its original lease",
            ));
        }
        Ok(Some(id))
    }

    /// Refuse what would stop [`Self::checkpoint`] from committing: a missing
    /// committer identity, or inline Git configuration on a graph ref. A
    /// local checkpoint (profile C) makes no commit and needs neither.
    pub fn check_committer(
        &self,
        call: &Call,
        config: &mdkg_graph::config::Config,
    ) -> Result<(), GraphError> {
        if crate::record::create::in_store_work(config, "checkpoint") {
            return Ok(());
        }
        let settings = &call.inputs.git_commit_config;
        match call.mode()? {
            crate::Mode::Checkout => {
                crate::graph_write::checkpoint_identity(&self.checkout, settings).map(drop)
            }
            crate::Mode::Ref => {
                mdkg_graph::refwrite::identity::native_commit_identity(&self.checkout, settings)
                    .map(drop)
                    .map_err(crate::leases::graph::from_write)
            }
        }
    }

    pub fn checkpoint(
        &self,
        parent: &Call,
        summary: &Summary,
        row: &Row,
    ) -> Result<String, GraphError> {
        self.with_call(parent, Access::Write, |call| {
            let _writer = if self.registered {
                worktree::lock_graph_writer_unless_held(&self.checkout)
                    .map_err(|e| e.into_graph_error())?
            } else {
                None
            };
            let req = NewRequest {
                node_type: "checkpoint".into(),
                title: vec![summary.title.clone()],
                status: Some("done".into()),
                priority: Some(9),
                kind: Some("handoff".into()),
                body: Some(summary.body.clone()),
                refs: row.result.prior_pin.clone().into_iter().collect(),
                tags: vec!["handover".into(), "checkpoint".into()],
                owners: vec!["orchestrator".into()],
                request_id: Some(row.node_key.clone()),
                epic: None,
                parent: None,
                prev: None,
                next: None,
                scope: vec![],
                relates: vec![],
                blocked_by: vec![],
                blocks: vec![],
                skills: vec![],
            };
            let new: NewData = crate::leases::graph::with_native_writer(&call.inputs, || {
                data(crate::record::new::new(call, &req))
            })?;
            let id = new.node["id"]
                .as_str()
                .ok_or_else(|| invalid("checkpoint has no ID"))?
                .to_owned();
            if call.mode()? == crate::Mode::Checkout && !new.local {
                let path = new.node["path"]
                    .as_str()
                    .ok_or_else(|| invalid("checkpoint has no path"))?;
                crate::graph_write::commit_checkpoint(
                    &self.checkout,
                    path,
                    &id,
                    &call.inputs.git_commit_config,
                )?;
            }
            Ok(id)
        })
    }

    pub fn delivery_exists(&self, call: &Call, to: &str, row: &Row) -> Result<bool, GraphError> {
        let found = self.read_store(call, |store| {
            let message = match store.message(&row.mail_key, call.now_ms()) {
                Err(mdkg_coord_sqlite::mail::MailError::UnknownMessage(_)) => return Ok(None),
                other => other.map_err(mail::mail_error)?,
            };
            let flow = store
                .message_flow(&row.mail_key)
                .map_err(mail::ledger_error)?;
            Ok(Some((message, flow)))
        })?;
        let Some((message, flow)) = found.flatten() else {
            return Ok(false);
        };
        let checkpoint = row.checkpoint()?;
        let pack = self.read_snapshot(checkpoint)?;
        let parts = serde_json::json!([{"kind": "text", "text": pack}]);
        let (_, digest, _) =
            mdkg_coord_sqlite::mail::body_digest(&parts).map_err(|e| invalid(e.to_string()))?;
        if Some(message.sender.as_str()) != call.actor()
            || message.kind != "handoff"
            || message.to() != [to]
            || message.digest != digest
            || !matches!(flow.nodes.as_slice(), [node] if node.id == checkpoint)
        {
            return Err(invalid(
                "handover message ID is already in use by a different delivery",
            ));
        }
        Ok(true)
    }

    pub fn send(
        &self,
        parent: &Call,
        to: &str,
        id: &str,
        key: &str,
        pack: String,
    ) -> Result<(), GraphError> {
        self.with_call(parent, Access::Write, |call| {
            let request = mail::sending::SendRequest {
                to: Some(vec![to.into()]),
                kind: "handoff".into(),
                node: vec![id.into()],
                id: Some(key.into()),
                text: vec![pack],
                ..Default::default()
            };
            let sent = data(mail::sending::send(call, &request))?;
            if sent.message.to != [to] || sent.message.message_id != key {
                return Err(invalid(
                    "handover mail was not delivered to the named mailbox",
                ));
            }
            Ok(())
        })
    }

    pub fn release(&self, parent: &Call, lease: &str) -> Result<String, GraphError> {
        self.with_call(parent, Access::Write, |call| {
            let active = self
                .read_store(call, |store| Self::role(store, call.now_ms()))?
                .flatten();
            if !active
                .is_some_and(|(owner, id)| Some(owner.as_str()) == call.actor() && id == lease)
            {
                return Ok("original lease ended".into());
            }
            // Release by immutable lease ID. A same-actor successor is distinct.
            let inputs = Inputs::of(call)?;
            let repo = inputs.repo(call.root())?;
            let result = data(crate::leases::release::local(
                &repo,
                &inputs,
                ReleaseTarget::Named(lease),
                &mut Vec::new(),
            )?)?;
            Ok(if result.lease.status == "released" {
                "released"
            } else {
                "original lease ended"
            }
            .into())
        })
    }
}
