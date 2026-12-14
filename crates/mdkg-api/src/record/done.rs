//! `done`: a work item finished, its node file set `done` and recorded under
//! its lease, after its gate passes or records its residuals, judged at the
//! task's merged head with `--at`; `--checkpoint` also makes a checkpoint
//! node covering it. One handler for the CLI, MCP and serve.

use mdkg_coord::{Command, Scope, Settlement};
use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::frontmatter::Value as FmValue;
use mdkg_format::node::WORK_TYPES;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{GraphError, IndexNode};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::entries::settling::SettleCheck;
use crate::leases::holds::require_authority_hold;
use crate::leases::inputs::Inputs;
use crate::leases::model::refusal;
use crate::leases::repo::{Repo, require_writable};
use crate::record::create::{NewSpec, bad, today};
use crate::record::edits::{Edit, changed_under, held_elsewhere};
use crate::record::publish::{Effects, RequestIds};
use crate::store::{git_error, store_error};
use crate::{Call, GraphRef, Report};

#[derive(Debug, serde::Deserialize, Serialize, JsonSchema)]
pub struct DoneData {
    #[schemars(with = "crate::records::NodeRecord")]
    pub node: Value,
    /// The git commit holding the work.
    pub commit: String,
    pub changesets: Vec<String>,
    /// The checkpoint node created with `--checkpoint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    /// The node was already done, with nothing of it left to finish:
    /// nothing was committed or recorded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub already_done: bool,
    /// The entries `--residual` recorded residuals on (`<node>#F3`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub residuals: Vec<String>,
}

/// Refuses when someone else holds `node`, at its leaf or under another
/// name, or when `actor` claimed it in its running turn.
fn refuse_other_holder(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    node: &IndexNode,
    leaf: &Scope,
    now: u64,
) -> Result<(), GraphError> {
    let state = store.coordinator().map_err(store_error)?;
    let key = repo.node_key(leaf, &node.qid);
    if let Some(h) = state
        .holders(leaf)
        .find(|l| l.owner != actor && l.deadline > now)
        .or_else(|| {
            state
                .node_holder(&key)
                .filter(|h| &h.scope != leaf && h.deadline > now)
        })
    {
        return Err(held_elsewhere(&node.qid, h, actor));
    }
    // A node claimed in this turn is finished in the next.
    crate::leases::turn::refuse_in_turn(&state, actor, leaf, now)
}

#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DoneRequest {
    pub target: String,
    #[serde(default)]
    pub checkpoint: bool,
    pub residual: Option<String>,
    pub at: Option<String>,
    /// Text recorded with the completion in the ledger.
    pub reason: Option<String>,
}

/// `done`, with `--residual "<reason>"` when given:
/// a person's or a coordinator's residual for every failure of the gate a
/// residual may record, in one store transaction before anything else,
/// then `done` as usual. With `--at <sha>`, every step judges the gate at
/// that head, the task's merged head, which HEAD must already hold
/// ([`mdkg_api::entries::judge::judged_head`]).
pub(crate) fn done(call: &Call, req: &DoneRequest) -> Report<DoneData> {
    done_with(call, req, &|step| call.fault(step))
}

/// [`done`] with its write steps' fault hook (the call's own, except in
/// a test that acts between two steps).
fn done_with(
    call: &Call,
    req: &DoneRequest,
    fault: &dyn Fn(&str) -> Result<(), GraphError>,
) -> Report<DoneData> {
    // A person records a residual and nothing else of `done`: the call's
    // actor check let them through for that.
    if req.residual.is_none()
        && let Err(error) = crate::actor::check_actor(call.actor().unwrap_or_default())
    {
        return crate::op::failed(error.into());
    }
    if let Some(reason) = &req.reason {
        if reason.len() > mdkg_coord_sqlite::entries::TEXT_MAX {
            return crate::op::failed(bad(Code::EntryBadText, "the done reason exceeds 4 KiB"));
        }
        if crate::credentials::looks_secret(reason) {
            return crate::op::failed(bad(
                Code::MsgSecretRefused,
                "the done reason looks like it holds a credential",
            ));
        }
    }
    let lease = match Inputs::of(call) {
        Ok(lease) => lease,
        Err(error) => return crate::op::failed(error),
    };
    let mut notices = Vec::new();
    // Said whether or not what follows recording fails.
    let mut released = None;
    let result = (|| -> Result<Report<DoneData>, GraphError> {
        let repo = lease.repo(call.root())?;
        require_writable(&repo.top, repo.mode.is_some())?;
        let follower = refuse_unmerged_graph(&repo)?;
        let (at, residual) = (req.at.as_deref(), req.residual.as_deref());
        let node = {
            let (node, notes) = crate::entries::env::resolve_node(&repo, &req.target)?;
            notices.extend(notes);
            node
        };
        if req.reason.is_some() {
            crate::entries::ledger::node_link(&node)?;
        }
        let open = || repo.store_with_ttl(lease.clock.lease_ttl_ms);
        let inputs = crate::entries::ops::inputs(call, &open);
        let clock = || lease.clock.now_ms;
        let mut fx = Effects {
            fault,
            notices: Vec::new(),
            lease_ttl_ms: lease.clock.lease_ttl_ms,
            requests: RequestIds::default(),
            clock: &clock,
            session: lease.env.session.clone(),
        };
        if !WORK_TYPES.contains(&node.node_type.as_str()) || node.node_type == "goal" {
            let hint = if node.node_type == "goal" {
                format!("use `{BIN} goal done`")
            } else {
                "`done` is for work items".to_string()
            };
            // The handle was typed, so it isn't echoed in an error.
            return Err(bad(
                Code::NodeNotWork,
                format!("that node is a {}", node.node_type),
            )
            .with_hint(hint));
        }
        // Refuse before recording residuals or opening the store. Leave a
        // completed node's no-op retry alone. The creator checks again if
        // an interrupted completion actually needs a checkpoint.
        let make_checkpoint = req.checkpoint && node.node_type != "checkpoint";
        if make_checkpoint && repo.mode.is_none() && node.status.as_deref() != Some("done") {
            let config = mdkg_graph::config::load(&repo.root)?;
            crate::record::create::require_node_writer(&repo, &config, "checkpoint")?;
        }
        let actor = repo.actor(lease.actor.clone());
        // Refused before the store is touched.
        let leaf = repo.leaf(&node.path)?;
        // The head the gate is judged at, checked before anything is
        // recorded: a head HEAD doesn't hold refuses here.
        let judged = crate::entries::judge::judged_head(&repo, &inputs, &node, at, residual)?;
        if judged.itself {
            crate::entries::judge::require_head_authority(&repo, &inputs, &node, &actor)?;
        }
        let head = judged.head;
        // Step 1: the residuals first, all or none. They hold whether or
        // not `done` finishes, so a rerun's gate passes on them. A `done`
        // that would be refused for the lease records none (e2e 0.7.1 S1).
        let residuals = match req.residual.as_deref() {
            Some(reason) => {
                require_authority_hold(
                    &repo,
                    &actor,
                    &leaf,
                    Some(&node.qid),
                    lease.clock,
                    &lease.env,
                    &mut notices,
                )?;
                let mut store = repo.store_with_ttl(lease.clock.lease_ttl_ms)?;
                let now = lease.clock.now_ms;
                repo.observe(&mut store, now)?;
                refuse_other_holder(&repo, &mut store, &actor, &node, &leaf, now)?;
                crate::entries::judge::record_done_fixes(
                    &repo,
                    &inputs,
                    &node,
                    head.as_deref(),
                    &actor,
                    &mut store,
                )?;
                crate::entries::judge::record_residuals(
                    &repo,
                    &inputs,
                    &node,
                    &actor,
                    reason,
                    head.as_deref(),
                )?
            }
            None => Vec::new(),
        };
        // Already done, committed, and nothing of a `done` left to finish
        // (no lease of yours on it, no review or blocked state): says so,
        // and commits or records nothing, so a second `done` never makes a
        // second commit or changeset. An interrupted `done` (a crash or a
        // failed write after its file was written) goes on below and
        // finishes; a done mark it didn't get to is set here. A profile C
        // node's file is its record.
        if node.status.as_deref() == Some("done")
            && (crate::place::is_store_scope(&leaf)
                || repo
                    .graph_git()
                    .unchanged_since_head(leaf.as_str())
                    .map_err(|error| {
                        if repo.mode.is_some() && error.kind() == std::io::ErrorKind::Unsupported {
                            GraphError::failure(Code::HistoryUnreadable, error.to_string())
                        } else {
                            git_error(error)
                        }
                    })?)
            && let Some(mut report) = already_done(
                call,
                &lease,
                &repo,
                &actor,
                &node,
                &leaf,
                req,
                head.as_deref(),
                &mut notices,
            )?
        {
            if let Some(d) = report.data.as_mut() {
                d.residuals = residuals;
            }
            return Ok(report);
        }
        let held = require_authority_hold(
            &repo,
            &actor,
            &leaf,
            Some(&node.qid),
            lease.clock,
            &lease.env,
            &mut notices,
        )?;
        let mut store = repo.store_with_ttl(lease.clock.lease_ttl_ms)?;
        let now = lease.clock.now_ms;
        repo.observe(&mut store, now)?;
        let mut created = Vec::new();
        let mut checkpoint_id = None;
        // Fail before writing a checkpoint if someone else holds the node,
        // here or under another name.
        refuse_other_holder(&repo, &mut store, &actor, &node, &leaf, now)?;
        // A commit's `Fixes:` trailer since the last round fixes its
        // finding before the gate reads it.
        crate::entries::judge::record_done_fixes(
            &repo,
            &inputs,
            &node,
            head.as_deref(),
            &actor,
            &mut store,
        )?;
        // The gate: the pre-check at HEAD, refusing with nothing written; the
        // settling transaction evaluates it again. Its env reads only git
        // objects and takes no graph lock. Git work's node as this read has
        // it. The gate judges its requirements, the `# Ledger` section comes
        // from it, and the write compares the node's bytes with it under the
        // lease (in ref mode, at the graph tip in the write session),
        // refusing if they moved on: the gate and the write see one revision.
        // Local work is its own record and reads nothing here.
        let text = if crate::place::is_store_scope(&leaf) {
            None
        } else {
            Some(
                std::fs::read_to_string(repo.root.join(&node.path)).map_err(|e| {
                    GraphError::failure(
                        Code::IoReadFailed,
                        format!("can't read {}: {e}", node.path),
                    )
                })?,
            )
        };
        let judged_node = match &text {
            Some(text) => {
                let bounds = mdkg_format::frontmatter::source_bounds(text, &node.path)
                    .map_err(|e| GraphError::from_format(&e, &repo.root))?;
                IndexNode {
                    body: text[bounds.body_start..].to_string(),
                    ..node.clone()
                }
            }
            None => node.clone(),
        };
        let mut settling =
            crate::entries::settling::Settling::new(&repo, &inputs, &judged_node, &actor)?
                .judged_at(head.clone())
                .straight(judged.straight)
                .reason(req.reason.as_deref());
        settling.precheck(&store)?;
        // Git work's `# Ledger` section, in the same commit as the status,
        // through the edit's content; local work writes none.
        let (content, unwritten) = match &text {
            Some(text) => settling.ledger_text(&store, text)?,
            None => (None, None),
        };
        let expect = text
            .as_deref()
            .map(|t| mdkg_format::Digest::of_bytes(t.as_bytes()));
        let mut new = Vec::new();
        // A checkpoint already records the work; finishing it must not
        // wrap it in another checkpoint, even with --checkpoint.
        if make_checkpoint {
            let spec = NewSpec {
                node_type: "checkpoint".into(),
                title: format!("{}: {}", crate::records::display_ref(&node.qid), node.title),
                scope: vec![node.id.clone()],
                ..NewSpec::default()
            };
            // In ref mode `create` publishes on its own, so the checkpoint
            // goes in the edit's write session instead: a refused edit
            // publishes neither. A checkout's commit already takes both,
            // and removes the checkpoint if the edit fails before it.
            let file = match &repo.mode {
                Some(_) => new_file(&repo, &spec, &mut fx)?,
                None => None,
            };
            match file {
                Some(file) => {
                    checkpoint_id = Some(file.id.clone());
                    new.push(file);
                }
                None => {
                    let (id, rel) = crate::record::create::create(
                        &repo, &mut store, &actor, &spec, now, &mut fx,
                    )?;
                    checkpoint_id = Some(id);
                    created.push(rel);
                }
            }
        }
        let mut fields = vec![("status", FmValue::String("done".into()))];
        // Cleanup of an already-done local revision must not create a new
        // revision just by rewriting its generated completion timestamp.
        if !crate::place::is_store_scope(&leaf) || node.status.as_deref() != Some("done") {
            fields.push(("updated", FmValue::String(today(&repo, now))));
        }
        let edit = Edit {
            node: node.clone(),
            fields,
            content,
            changes: Vec::new(),
            expect,
        };
        let message = format!("{}: done", crate::records::display_ref(&node.qid));
        // On failure before its git commit, record_edits removes the
        // checkpoint again, so none is left for work that wasn't recorded. A
        // done mark, so other worktrees see it done before the merge: in the
        // same transaction as the changeset (and the end of the lease), so no
        // claim can land between them.
        let mark_leaf = leaf.clone();
        let mark_actor = actor.clone();
        let mark = move |changeset| Command::SetWork {
            leaf: mark_leaf.clone(),
            status: Some("done".into()),
            changeset: Some(changeset),
            actor: mark_actor.clone(),
            now,
        };
        // Git work settles in the mark's transaction: a failing gate rolls
        // the changeset and the mark back, leaving the commit unsettled.
        let recorded = crate::record::edits::record_edits_marked(
            &repo,
            &mut store,
            &actor,
            &new,
            edit,
            &created,
            &message,
            now,
            &mark,
            Some(&mut settling),
            &mut fx,
        );
        let recorded = match recorded {
            Ok((r, _)) => r,
            Err(e) => return Err(settling.refusal().unwrap_or(e)),
        };
        // Committed on the main ref: a graph checkout that follows it
        // catches up now, before a write there could commit from its old
        // tip.
        if let Some(follower) = &follower {
            follower.catch_up();
        }
        // Recorded: whatever fails next, the authority's lease goes too.
        released = release_at_authority(&repo, &actor, &leaf, held.as_ref(), &lease.env);
        // A local node has no changeset: its file is its lasting record.
        // Journal completion for receipts, then clear the temporary state
        // in the same transaction. Readers see no coordinator mark that
        // could outlast the file, and the lease is released only below.
        if recorded.changesets.is_empty() {
            let bytes = std::fs::read(repo.root.join(&node.path)).map_err(|e| {
                GraphError::failure(
                    Code::IoReadFailed,
                    format!("can't read completed node revision: {e}"),
                )
            })?;
            let revision = mdkg_format::Digest::of_bytes(&bytes).to_string();
            // Local work settles in `complete_local`'s transaction; a
            // failing gate leaves the file done and unsettled, and the
            // lease held, until a rerun passes.
            let marked = {
                let mut hook = |tx: &rusqlite::Connection| settling.settle_local(tx, &bytes);
                store.complete_local_checked(
                    &leaf,
                    &repo.node_key(&leaf, &node.qid),
                    &actor,
                    &revision,
                    now,
                    Some(&mut hook),
                )
            }
            .map_err(store_error)?;
            if !marked.checked {
                return Err(settling.refusal().unwrap_or_else(|| {
                    store_error(StoreError::Log("the settle was refused".into()))
                }));
            }
            for outcome in std::iter::once(&marked.first).chain(marked.second.iter()) {
                if let Some(error) = outcome.error() {
                    return Err(refusal(error));
                }
            }
            if !marked.recorded || marked.second.is_none() {
                return Err(store_error(StoreError::Log(
                    "local completion and its status clear were not recorded together".into(),
                )));
            }
        }
        fault("marked")?;
        recorded.release_store_leases(&mut store, &actor, now)?;
        fault("released")?;
        notices.append(&mut fx.notices);
        let (value, warnings) = node_value(call, &repo, &node.qid, &mut notices)?;
        let mut report = Report::ok(DoneData {
            node: value,
            commit: recorded.commit,
            changesets: recorded.changesets,
            checkpoint: checkpoint_id,
            already_done: false,
            residuals,
        });
        report.diagnostics.extend(warnings);
        report.diagnostics.extend(unwritten);
        Ok(report)
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(released);
    report.diagnostics.extend(notices);
    report
}

/// `spec`'s node, minted, rendered and checked as `new` makes it, for the
/// edit's write to place in the same write session
/// ([`crate::record::edits::NewFile`]): `done`'s checkpoint in ref mode,
/// so a refused edit publishes no checkpoint. `None` where
/// [`crate::record::create::create`] must make it: a format 0.6 graph or
/// local work (profile C).
fn new_file(
    repo: &Repo,
    spec: &NewSpec,
    fx: &mut Effects<'_>,
) -> Result<Option<crate::record::edits::NewFile>, GraphError> {
    use crate::record::create::{folder_for, in_store_work, render_v07};
    let t = spec.node_type.as_str();
    let Some(folder) = folder_for(t) else {
        return Ok(None);
    };
    let config = mdkg_graph::config::load(&repo.root)?;
    if config.format != mdkg_format::node::FormatVersion::V07 || in_store_work(&config, t) {
        return Ok(None);
    }
    let index = mdkg_graph::index::build(&repo.root, &config)?;
    let id =
        mdkg_format::NodeId::mint(t).map_err(|e| bad(Code::UsageUnsupportedType, e.to_string()))?;
    let (stem, content) = render_v07(repo, &config, &index, spec, folder, None, &id, fx)?;
    Ok(Some(crate::record::edits::NewFile {
        id: id.to_string(),
        folder,
        stem,
        content,
    }))
}

/// `done` on a node whose committed file already says done. `None` hands
/// it to the full command: your lease on it is still held (an interrupted
/// `done`, rerun; it may make one more commit, and the lease's own check
/// still guards it), or, for a profile C node (its file is its record), a
/// review or blocked state is left.
/// Otherwise nothing is committed:
/// - this version is recorded (a changeset of yours holding exactly HEAD's
///   bytes; its mark is set, and a review or blocked state cleared, if
///   missing) or main already holds it: the no-op, saying so;
/// - it isn't, and main changed the node in a commit HEAD lacks: the
///   conflict, with how to merge;
/// - it isn't (only after a crash): an error naming the commands that
///   record it.
#[allow(clippy::too_many_arguments)]
fn already_done(
    call: &Call,
    lease: &Inputs,
    repo: &Repo,
    actor: &str,
    node: &IndexNode,
    leaf: &Scope,
    req: &DoneRequest,
    judged: Option<&str>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Option<Report<DoneData>>, GraphError> {
    let mut store = repo.store_with_ttl(lease.clock.lease_ttl_ms)?;
    let now = lease.clock.now_ms;
    repo.observe(&mut store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    let leased = state
        .holders(leaf)
        .any(|l| l.owner == actor && l.deadline > now);
    let pending = state.work(leaf).is_some();
    let skipped = if req.checkpoint {
        "; no checkpoint written"
    } else {
        ""
    };
    let said = |value: Value, warnings: Vec<Diagnostic>, commit: String| {
        let mut report = Report::ok(DoneData {
            node: value,
            commit,
            changesets: Vec::new(),
            checkpoint: None,
            already_done: true,
            residuals: Vec::new(),
        });
        report.diagnostics.extend(warnings);
        report.diagnostics.push(Diagnostic::warning(
            Code::CoordNodeDone,
            format!(
                "{} is already done: nothing to commit or record{skipped}",
                crate::records::display_ref(&node.qid)
            ),
        ));
        report
    };
    if crate::place::is_store_scope(leaf) {
        if leased || pending {
            return Ok(None);
        }
        let (value, warnings) = node_value(call, repo, &node.qid, notices)?;
        return Ok(Some(said(value, warnings, String::new())));
    }
    // HEAD (the cache's C in ref mode) and the settle ref pinned once;
    // this version is that commit's bytes.
    let seam = repo.graph_git();
    let branch = seam.settle_ref();
    let head = seam.head().map_err(git_error)?.commit;
    let version = seam
        .leaves(&head, leaf.as_str())
        .map_err(git_error)?
        .get(leaf)
        .cloned();
    // A changeset of yours holding exactly this version.
    let recorded = state
        .changesets()
        .filter(|c| {
            c.owner == actor
                && c.state != Settlement::Abandoned
                && c.changes.get(leaf).is_some_and(|v| *v == version)
        })
        .map(|c| (c.id, c.state))
        .max_by_key(|(id, _)| id.0);
    // Recover the pinned revision. When a done mark or status update is
    // needed, the settle runs inside its transaction, after the coordinator
    // accepts the update. A refused update cannot leave a settle receipt.
    let mut recover = |changeset: Option<mdkg_coord::ChangesetId>,
                       needs_mark: bool,
                       guard_version: bool|
     -> Result<(), GraphError> {
        let open = || repo.store_with_ttl(lease.clock.lease_ttl_ms);
        let inputs = crate::entries::ops::inputs(call, &open);
        let mut settling = crate::entries::settling::Settling::new(repo, &inputs, node, actor)?
            .judged_at(judged.map(str::to_string))
            .reason(req.reason.as_deref());
        let needs_settle = settling.unsettled_at(&store, &head)?;
        if needs_settle {
            SettleCheck::warm(&mut settling, &store, &head);
        }
        let ledger_changeset = changeset.map(|id| id.to_string());
        let mut check =
            |tx: &rusqlite::Connection| settling.settle_git(tx, &head, ledger_changeset.as_deref());
        let checked_with_mark = if needs_mark {
            let mut moved = false;
            let outcome = store.execute_with_chain(
                |c| {
                    // A review or blocked state set on a newer version stays.
                    if guard_version && c.leaf(leaf).and_then(|l| l.current()) != version.as_deref()
                    {
                        moved = true;
                        return Err(mdkg_coord_sqlite::StoreError::Schema("moved".into()));
                    }
                    Ok(Command::SetWork {
                        leaf: leaf.clone(),
                        status: Some("done".into()),
                        changeset,
                        actor: actor.to_string(),
                        now,
                    })
                },
                |_, _| None,
                if needs_settle { Some(&mut check) } else { None },
            );
            match outcome {
                Err(_) if moved => None,
                Err(e) => return Err(store_error(e)),
                Ok(chain) => {
                    if let Some(error) = chain.outcomes[0].error() {
                        return Err(refusal(error));
                    }
                    Some(chain.checked)
                }
            }
        } else {
            None
        };
        let checked = match checked_with_mark {
            Some(checked) => checked,
            // There is no status update for this revision.
            None if needs_settle => store.check_alone(&mut check).map_err(store_error)?,
            None => true,
        };
        if checked {
            Ok(())
        } else {
            Err(settling
                .refusal()
                .unwrap_or_else(|| GraphError::failure(Code::EntryGit, "the settle refused")))
        }
    };
    if let Some((changeset, settled)) = recorded {
        let committed = settled == Settlement::Committed;
        let needs_mark = pending || (!committed && state.done_mark(leaf) != Some(changeset));
        recover(Some(changeset), needs_mark, committed)?;
        let (value, warnings) = node_value(call, repo, &node.qid, notices)?;
        return Ok(Some(said(value, warnings, head)));
    }
    let main = seam.commit_of(&branch).map_err(git_error)?;
    // Main (the graph ref) already has this version: it landed there.
    if seam
        .same_under(&main, &head, leaf.as_str())
        .map_err(git_error)?
    {
        // Main's file records the done status. Replace temporary work
        // state only if it still applies to this version.
        recover(None, pending, true)?;
        let (value, warnings) = node_value(call, repo, &node.qid, notices)?;
        return Ok(Some(said(value, warnings, head)));
    }
    // Not recorded. Main changed the node in a commit HEAD lacks: a
    // conflict, never recorded over.
    if seam
        .touched_between(&head, &main, leaf.as_str())
        .map_err(git_error)?
    {
        let (changer, hint) = if repo.mode.is_some() {
            ("the graph", changed_under(repo, &branch, leaf.as_str()))
        } else {
            (
                "main",
                format!(
                    "merge main into your branch (`git merge {}`), resolve {}, and commit; your \
                     work lands with your branch",
                    crate::shown::shown(&branch),
                    crate::shown::shown(leaf.as_str())
                ),
            )
        };
        return Err(GraphError::conflict(
            Code::CoordCasFailed,
            format!(
                "{} is done here but not recorded: {changer} changed it under your lease",
                crate::records::display_ref(&node.qid)
            ),
        )
        .with_hint(hint));
    }
    // Your lease is still held: the full command reruns, and the lease's
    // own check guards it (main's changes since were checked just above).
    if leased {
        return Ok(None);
    }
    // Committed but not recorded: a `done` stopped after its commit. Only a
    // lease records the changeset and mark other worktrees read, so the
    // claimed rerun settles it; the gate at HEAD runs first, writing nothing,
    // so its failures are fixed or accepted before that. It reads HEAD as
    // pinned above. An error other than a failing gate keeps the hint, with
    // the error as a warning: claim and done check everything again.
    let open = || repo.store_with_ttl(lease.clock.lease_ttl_ms);
    let inputs = crate::entries::ops::inputs(call, &open);
    let checked =
        crate::entries::settling::Settling::new(repo, &inputs, node, actor).and_then(|s| {
            s.judged_at(judged.map(str::to_string))
                .precheck_at(&store, &head)
        });
    let warning = match checked {
        Ok(()) => None,
        Err(e) if e.code() == Code::EntryGateFailed => return Err(e),
        Err(e) => {
            let mut d = *e.diagnostic;
            d.severity = Severity::Warning;
            Some(d)
        }
    };
    let handle = crate::records::display_ref(&node.qid);
    let no_lease = GraphError::not_found(
        Code::CoordNoLease,
        format!("{handle} is done and committed here, but not recorded (a done was interrupted)"),
    )
    .with_hint(format!(
        "record it: `{BIN} claim {handle}`, then `{BIN} done {handle}` (which may make one more \
         commit)"
    ));
    match warning {
        None => Err(no_lease),
        Some(w) => {
            let mut report = crate::op::failed(no_lease);
            report.diagnostics.push(w);
            Ok(Some(report))
        }
    }
}

/// The node's record as `done` and `new` report it: its effective view,
/// read from the same graph the call is on.
pub(crate) fn node_value(
    call: &Call,
    repo: &Repo,
    id: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<(Value, Vec<Diagnostic>), GraphError> {
    use mdkg_graph::resolve::{Resolution, resolve_error, resolve_qid};
    let config = mdkg_graph::config::load(&repo.root)?;
    let mut index = mdkg_graph::index::build(&repo.root, &config)?;
    let (view, warnings) =
        crate::view::effective_or_warn(crate::view::open(call, notices), &mut index.nodes);
    let node = match resolve_qid(&index, id, None) {
        Resolution::Ok(qid) => index.get(&qid).cloned(),
        other => return Err(resolve_error("id", id, &other, None)),
    }
    .ok_or_else(crate::leases::repo::no_node_matches)?;
    let value = crate::records::records(view.as_ref(), &[&node], &[])
        .pop()
        .unwrap_or(Value::Null);
    Ok((value, warnings))
}

/// After the node is recorded: with a lease authority, release there the
/// node's own lease (`held`, as the hold check found it), by id, so
/// `renew` doesn't keep it forever. A folder lease covering the node stays:
/// recording here committed only the node, so the folder's other files may
/// still hold work. Best effort: a warning if it fails.
pub(crate) fn release_at_authority(
    repo: &Repo,
    actor: &str,
    leaf: &Scope,
    held: Option<&crate::leases::model::LeaseRecord>,
    env: &crate::config::CallerEnv,
) -> Option<Diagnostic> {
    let held = held?;
    let scope = Scope::new(held.scope.as_str());
    if scope != *leaf {
        return Some(
            Diagnostic::new(
                Code::CoordAuthorityRemote,
                Severity::Info,
                format!(
                    "the lease authority still holds a folder lease ({}) that covers this node: \
                     release it when the folder's work is recorded",
                    crate::shown::shown(&held.id)
                ),
            )
            .at(scope.to_string(), None)
            .with_hint(format!(
                "`{BIN} release {}` (renew keeps it alive until then, if this build still \
                 grants it)",
                crate::leases::engine::safe_target(repo, &scope)
            )),
        );
    }
    let warn = || {
        Diagnostic::warning(
            Code::CoordAuthorityRemote,
            format!(
                "recorded, but the lease authority may still hold its lease ({})",
                crate::shown::shown(&held.id)
            ),
        )
        .at(scope.to_string(), None)
        .with_hint(format!(
            "release it there: `{BIN} release {}`",
            crate::leases::engine::safe_target(repo, &scope)
        ))
    };
    let authority = match crate::leases::authority::find(repo, env) {
        Ok(Some(a)) => a,
        Ok(None) => return None,
        Err(_) => return Some(warn()),
    };
    let released: Result<Report<Value>, GraphError> = authority.delegate(
        &repo.root,
        "release",
        std::slice::from_ref(&held.id),
        &[("--as", Some(actor.to_string()))],
    );
    match released {
        Ok(r) if r.failure.is_none() => None,
        _ => Some(warn()),
    }
}

/// Checkout mode: `done` run on the main ref, outside the registered graph
/// checkout, while the graph branch holds commits the main ref lacks,
/// would commit the node on the main ref and leave the two diverged: the
/// graph checkout only fast-forwards from the main ref. Refused as a
/// conflict naming the graph checkout and the merge that makes it safe.
/// Ref mode, other branches, and a registration that can't be read (which
/// `doctor` reports) pass. A graph checkout that just follows the main ref
/// (one user on main) passes too, returned so `done` can fast-forward it
/// after its commit ([`GraphFollower::catch_up`]): a graph-checkout write
/// in between would commit from the old tip and diverge.
///
/// The main ref is the config's (`mdkg.mainRef`, then `main`), never the
/// caller's environment: an agent's environment mustn't redirect the
/// check (the credentials-and-environment boundary rule).
fn refuse_unmerged_graph(repo: &Repo) -> Result<Option<GraphFollower>, GraphError> {
    use mdkg_coord_sqlite::git;
    use mdkg_session::install::worktree;
    if repo.mode.is_some() {
        return Ok(None);
    }
    let Ok(Some(graph)) = worktree::registered_graph_checkout(&repo.top) else {
        return Ok(None);
    };
    let canonical =
        |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if canonical(&graph) == canonical(&repo.top) {
        return Ok(None);
    }
    let main = mdkg_git::configured_main_ref(&repo.top);
    let head = git::head(&repo.top).map_err(git_error)?;
    if head.branch != main {
        return Ok(None);
    }
    let tip = git::head(&graph).map_err(git_error)?;
    if mdkg_git::history::is_ancestor_of(&repo.top, &tip.commit, "HEAD").map_err(git_error)? {
        return Ok(Some(GraphFollower { graph, main }));
    }
    Err(GraphError::conflict(
        Code::GraphUnmerged,
        format!(
            "the graph checkout's branch {} has commits {main} lacks, so a commit here on \
             {main} would leave them diverged",
            tip.branch
        ),
    )
    .with_hint(format!(
        "run `{BIN} done` in the graph checkout ({}), or merge {} into {main} first",
        crate::shown::shown_path(&graph.display().to_string()),
        tip.branch
    )))
}

/// A registered graph checkout that follows the main ref a `done` commits on.
struct GraphFollower {
    graph: std::path::PathBuf,
    main: String,
}

impl GraphFollower {
    /// Fast-forward the graph checkout to the main ref's new commit, as a
    /// supervisor's refresh between turns does. Best effort: a busy,
    /// dirty or frozen checkout is left for the next refresh, and the
    /// commit on the main ref stands either way.
    fn catch_up(&self) {
        let _ = mdkg_session::install::worktree::refresh_graph(&self.graph, &self.main, false);
    }
}

#[cfg(test)]
mod tests {
    //! `done` computes its `# Ledger` section from the node as it read it,
    //! before the lease; a change to the node between that read and the write
    //! is never overwritten. The write refuses (`graph.write_stale`, a
    //! conflict) with the change kept, and the same `done` run again keeps
    //! it.
    use super::*;
    use serde_json::json;
    use std::path::{Path, PathBuf};

    const TASK: &str = "task-01918900-0000-7000-8000-0000000000d1";
    const GRAPH: &str = "refs/heads/mdkg-graph";
    const NOTE: &str = "Written while done ran.";

    fn rel() -> String {
        format!(".mdkg/work/{TASK}.md")
    }

    fn body(extra: &str) -> String {
        format!(
            "---\nid: {TASK}\ntype: task\ntitle: Race\nstatus: todo\ncreated: \
             2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n{extra}"
        )
    }

    /// A repository with a hermetic git: no global or system config.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    impl Scratch {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-done-race-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(&dir).expect("tmp");
            let s = Self(std::fs::canonicalize(&dir).expect("canonical"));
            crate::test_git::init(&s.0, "trunk");
            s.git(&["config", "user.name", "Graph Test"]);
            s.git(&["config", "user.email", "graph@example.invalid"]);
            s.git(&["config", "mdkg.mainRef", "trunk"]);
            s
        }

        fn git_with(&self, args: &[&str], index: Option<&Path>, input: Option<&str>) -> String {
            use std::io::Write as _;
            let mut cmd = std::process::Command::new("git");
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("GIT_") {
                    cmd.env_remove(key);
                }
            }
            if let Some(index) = index {
                cmd.env("GIT_INDEX_FILE", index);
            }
            cmd.current_dir(&self.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = cmd.spawn().expect("git");
            let mut stdin = child.stdin.take().expect("stdin");
            stdin
                .write_all(input.unwrap_or_default().as_bytes())
                .expect("stdin");
            drop(stdin);
            let out = child.wait_with_output().expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }

        fn git(&self, args: &[&str]) -> String {
            self.git_with(args, None, None)
        }

        /// A graph kept as the checkout's files, holding the task.
        fn checkout() -> Self {
            let s = Self::new();
            std::fs::create_dir_all(s.0.join(".mdkg/work")).expect("work");
            let config = json!({
                "schema_version": mdkg_graph::config::V07_SCHEMA_VERSION,
                "format_version": mdkg_graph::config::FORMAT_VERSION_07,
                "graph_id": "01918900-0000-7000-8000-0000000000d0",
                "work": {"location": "git"},
            });
            std::fs::write(
                s.0.join(".mdkg/config.json"),
                serde_json::to_vec_pretty(&config).expect("json"),
            )
            .expect("config");
            std::fs::write(s.0.join(rel()), body("")).expect("node");
            s.git(&["add", "-A"]);
            s.git(&["commit", "-q", "-m", "graph"]);
            s
        }

        /// A graph on the graph ref (ref mode), holding the task.
        fn graph_ref() -> Self {
            let s = Self::new();
            std::fs::write(s.0.join("code.rs"), "fn main() {}\n").expect("code");
            s.git(&["add", "code.rs"]);
            s.git(&["commit", "-q", "-m", "code"]);
            s.git(&["config", "mdkg.graph.ref", GRAPH]);
            let kernel = crate::Kernel::new(crate::Options {
                merge_driver: Some(PathBuf::from("mdkg")),
                ..crate::Options::default()
            });
            let init = kernel
                .at(&s.0, crate::OpenOptions::default())
                .expect("a folder")
                .call(crate::Caller {
                    actor: None,
                    ..crate::Caller::this_process()
                })
                .expect("a call")
                .run(
                    "graph.init",
                    &crate::Request {
                        op: "graph.init",
                        body: json!({"work": "shared"}),
                    },
                );
            assert_eq!(init.failure, None, "{:?}", init.diagnostics);
            s.put_on_graph(&body(""));
            s
        }

        /// Commits the task's file as `text` onto the graph ref, as a sync
        /// from another clone would.
        fn put_on_graph(&self, text: &str) {
            let blob = self.git_with(&["hash-object", "-w", "--stdin"], None, Some(text));
            let tip = self.git(&["rev-parse", GRAPH]);
            let index = self.0.join(".git/race-index");
            self.git_with(&["read-tree", &tip], Some(&index), None);
            self.git_with(
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("100644,{blob},{}", rel()),
                ],
                Some(&index),
                None,
            );
            let tree = self.git_with(&["write-tree"], Some(&index), None);
            let commit = self.git(&["commit-tree", &tree, "-p", &tip, "-m", "sync"]);
            self.git(&["update-ref", GRAPH, &commit, &tip]);
        }

        /// A call as `actor`, on the graph as an interface opens it: in
        /// ref mode bound to the graph ref (which brings the cache to the
        /// tip), as the CLI binds it before it dispatches.
        fn call_as(&self, actor: &str) -> Call {
            let graph = crate::Kernel::new(crate::Options::default())
                .open(&self.0, crate::OpenOptions::default())
                .expect("open");
            if graph.mode() == crate::Mode::Ref {
                let temp = std::env::temp_dir();
                let host = crate::leases::bind::Host {
                    config_files: None,
                    temp: &temp,
                    probe_limit: mdkg_git::probe::PROBE_LIMIT,
                };
                let fault = |_: &str| Ok(());
                let mut fx = Effects {
                    fault: &fault,
                    notices: Vec::new(),
                    lease_ttl_ms: mdkg_coord_sqlite::DEFAULT_TTL_MS,
                    requests: RequestIds::default(),
                    clock: &mdkg_format::time::now_ms,
                    session: None,
                };
                let files = crate::leases::bind::bind(&self.0, &host, false, &mut fx)
                    .expect("bind")
                    .expect("ref mode");
                graph.bind_files(&files).expect("bound");
            }
            graph
                .call(crate::Caller {
                    actor: Some(actor.into()),
                    ..crate::Caller::this_process()
                })
                .expect("call")
        }

        /// With `ask`, a person asks a question on the task, so `done`
        /// writes a `# Ledger` section computed from its read of the node;
        /// then the worker's call, which claims the task. One call at a
        /// time is bound, as in a CLI process: a second binding's shared
        /// graph lock would hold off the worker's write.
        fn claimed(&self, ask: bool) -> Call {
            let run = |call: &Call, op: &'static str, body: Value| {
                let report = call.run(op, &crate::Request { op, body });
                assert_eq!(report.failure, None, "{op}: {:?}", report.diagnostics);
            };
            if ask {
                let person = self.call_as("human:tester");
                let ask = json!({"node": TASK, "title": "Which way?", "text": "Either."});
                run(&person, "entry.ask", ask);
                drop(person);
                crate::leases::graph::unbind();
            }
            let worker = self.call_as("worker");
            run(&worker, "lease.claim", json!({"target": TASK}));
            worker
        }

        fn at_tip(&self) -> String {
            self.git(&["show", &format!("{GRAPH}:{}", rel())])
        }

        /// The checkpoint files the graph tip holds.
        fn checkpoints(&self) -> Vec<String> {
            self.git(&["ls-tree", "-r", "--name-only", GRAPH])
                .lines()
                .filter(|p| p.contains("/checkpoint-"))
                .map(str::to_owned)
                .collect()
        }
    }

    fn done_between(call: &Call, checkpoint: bool, between: &dyn Fn()) -> Report<DoneData> {
        let req = DoneRequest {
            target: TASK.into(),
            checkpoint,
            residual: None,
            at: None,
            reason: None,
        };
        // "leased": after done's read and its leases, before its write.
        done_with(call, &req, &|step| {
            if step == "leased" {
                between();
            }
            Ok(())
        })
    }

    fn refused_stale(report: &Report<DoneData>) {
        assert!(report.data.is_none(), "{:?}", report.diagnostics);
        let d = &report.diagnostics[0];
        assert_eq!(d.code, Code::GraphWriteStale, "{:?}", report.diagnostics);
        assert_eq!(report.failure, Some(mdkg_graph::ErrorKind::Conflict));
    }

    fn refused_terms(report: &Report<DoneData>) {
        assert!(report.data.is_none(), "{:?}", report.diagnostics);
        assert!(
            report
                .diagnostics
                .iter()
                .filter(|d| d.code == Code::EntryGateFailed)
                .filter_map(|d| d.hint.as_deref())
                .any(|hint| hint.contains("fresh disposition")),
            "{:?}",
            report.diagnostics
        );
    }

    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).expect("node").ino()
    }

    fn operation(call: &Call, op: &'static str, body: Value) -> Value {
        let report = call.run(op, &crate::Request { op, body });
        let data = report.data.expect("operation data");
        let failed = op == "entry.gate" && data["ok"].as_bool() == Some(false);
        let expected = failed.then_some(mdkg_graph::ErrorKind::Validation);
        assert_eq!(report.failure, expected, "{op} {:?}", report.diagnostics);
        data
    }

    fn disposition(s: &Scratch, id: &str, state: &str) {
        dispose_with_note(s, id, state, "checked");
    }

    fn dispose_with_note(s: &Scratch, id: &str, state: &str, text: &str) {
        let call = s.call_as("human:person");
        let result = operation(
            &call,
            "entry.req",
            json!({"node": TASK, "entry": id, "state": state, "text": text}),
        );
        assert_eq!(result["results"][0]["ok"], true);
        drop(call);
        crate::leases::graph::unbind();
    }

    #[test]
    fn verdict_edits() {
        let original = "\n# Requirements\n- R1 (adds edd-x): Save it. (verify: read it)\n";
        for state in ["met", "waived"] {
            for edit in [
                original.replace("Save", "Drop"),
                original.replace("edd-x", "edd-y"),
                original.replace("read", "check"),
            ] {
                let s = Scratch::graph_ref();
                s.put_on_graph(&body(original));
                disposition(&s, "R1", state);
                s.put_on_graph(&body(&edit));
                let call = s.claimed(false);
                let list = |state: &str| {
                    operation(
                        &call,
                        "entry.list",
                        json!({"node": TASK, "kind": "req", "state": state}),
                    )
                };
                assert_eq!(list(state)["entries"], json!([]));
                let current = list("unverified");
                assert_eq!(current["entries"][0]["id"], "R1");
                assert!(current["entries"][0].get("verified").is_none());
                let show = operation(&call, "entry.show", json!({"node": TASK, "entry": "R1"}));
                assert_eq!(show["entry"]["state"], "unverified");
                assert_eq!(show["history"][1]["to"], state);
                let req = operation(&call, "req.list", json!({"node": TASK}));
                assert_eq!(req["requirements"][0]["state"], "unverified");
                let gate = operation(&call, "entry.gate", json!({"node": TASK}));
                assert_eq!(gate["ok"], false, "{state} {edit}");
                assert_eq!(gate["failures"][0]["reason"], "requirements_open");
                assert_eq!(gate["failures"][0]["items"], json!(["R1"]));
                let hint = gate["failures"][0]["hint"].as_str().expect("gate hint");
                assert!(hint.contains("fresh disposition"));
                let many = operation(&call, "entry.gate_many", json!({"nodes": [TASK]}));
                assert_eq!(many["gates"][0]["failures"], gate["failures"]);
                let done = done_between(&call, false, &|| {});
                refused_terms(&done);
                assert!(s.at_tip().contains("status: todo"));
                drop(call);
                crate::leases::graph::unbind();

                dispose_with_note(&s, "R1", state, "checked new terms");
                let call = s.call_as("worker");
                let gate = operation(&call, "entry.gate", json!({"node": TASK}));
                assert_eq!(gate["ok"], true, "{state} {edit}");
                let done = done_between(&call, false, &|| {});
                assert_eq!(done.failure, None, "{:?}", done.diagnostics);
                assert!(s.at_tip().contains(&format!("- R1 {state}")));
                drop(call);
                crate::leases::graph::unbind();
            }
        }
    }

    #[test]
    fn notes_and_retirement() {
        let s = Scratch::graph_ref();
        let terms = "\n# Requirements\n- R1: Save it.\n- R2: Read it.\n- R3: Copy it.\n";
        s.put_on_graph(&body(terms));
        disposition(&s, "R1", "met");
        disposition(&s, "R2", "waived");
        disposition(&s, "R3", "waived");
        let retired = terms.replace("R2:", "R2 (retired):");
        s.put_on_graph(&body(&format!("New notes.\n{retired}\n# Notes\nAfter.\n")));
        let call = s.claimed(false);
        let list = operation(&call, "entry.list", json!({"node": TASK}));
        assert_eq!(list["entries"][0]["state"], "met");
        assert_eq!(list["entries"][1]["state"], "retired");
        assert_eq!(list["entries"][2]["state"], "waived");
        let all = operation(&call, "req.list", json!({"all": true}));
        let rows = &all["nodes"][0]["requirements"];
        assert_eq!(rows[0]["state"], "met");
        assert_eq!(rows[1]["state"], Value::Null);
        assert_eq!(rows[2]["state"], "waived");
        let done = done_between(&call, false, &|| {});
        assert_eq!(done.failure, None, "{:?}", done.diagnostics);
        assert!(s.at_tip().contains("- R2 waived (retired sha256:"));
        let tip = s.git(&["rev-parse", GRAPH]);
        drop(call);
        crate::leases::graph::unbind();
        let call = s.call_as("worker");
        let again = done_between(&call, false, &|| {});
        assert!(again.data.expect("settled").already_done);
        assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
        drop(call);
        crate::leases::graph::unbind();
    }

    #[test]
    fn authority_error() {
        use mdkg_coord_sqlite::entries::Env;

        let s = Scratch::checkout();
        let call = s.call_as("human:person");
        let repo = Repo::of_call(&call).expect("checkout");
        let open = || -> Result<Store, GraphError> { unreachable!("no write needed") };
        let inputs = crate::entries::ops::inputs(&call, &open);
        s.git(&["config", "mdkg.graph.ref", GRAPH]);
        let env = crate::entries::env::RepoEnv::git_only(&repo, &inputs).expect("git");
        let link = mdkg_coord_sqlite::ledger::NodeLink::of(TASK).expect("task");
        let failure = env
            .resolve_graph_first(TASK)
            .expect_err("missing graph ref");
        assert_eq!(failure.code(), Code::GraphAuthorityInvalid);
        let error = env.requirement_digest(&link, "R1").expect_err("refused");
        assert_eq!(error.code(), Some(failure.code().as_str()));
        assert_eq!(error.to_string(), failure.diagnostic.message);
    }

    #[test]
    fn legacy_done_views() {
        let s = Scratch::graph_ref();
        let terms = "\n# Requirements\n- R1: Save it.\n- R2: Read it.\n";
        s.put_on_graph(&body(terms));
        disposition(&s, "R1", "met");
        disposition(&s, "R2", "waived");
        let call = s.claimed(false);
        let done = done_between(&call, false, &|| {});
        assert_eq!(done.failure, None, "{:?}", done.diagnostics);
        drop(call);
        crate::leases::graph::unbind();

        // Simulate pre-upgrade entries without changing the settlement log.
        let path = mdkg_coord_sqlite::git::store_path(&s.0).expect("path");
        let db = rusqlite::Connection::open(path).expect("store");
        let sql = "UPDATE entries SET data = json_remove(data, '$.requirement_digest')";
        assert_eq!(db.execute(sql, []).expect("legacy rows"), 2);
        drop(db);
        let saved = s.at_tip();
        let notes = saved.replace("# Overview", "# Overview\nNotes added after settlement.");
        s.put_on_graph(&notes);
        let call = s.call_as("worker");
        // Also exercise a receipt that predates per-requirement digests.
        // Leave the log intact and strip the fields from an in-memory copy.
        let link = mdkg_coord_sqlite::ledger::NodeLink::of(TASK).expect("task");
        let store = Store::open_for_repo(&s.0, mdkg_coord_sqlite::DEFAULT_TTL_MS).expect("store");
        let mut records = store.ledger_settles(&link).expect("receipts");
        let record = &mut records[0];
        for row in record["requirements"].as_array_mut().expect("terms") {
            row.as_object_mut()
                .expect("row")
                .remove("requirement_digest");
        }
        let repo = Repo::of_call(&call).expect("repo");
        let (node, _) = crate::entries::env::resolve_node(&repo, TASK).expect("node");
        let states = crate::entries::ledger::receipt_states(&repo, &node, record);
        assert_eq!(states["R1"].state, "met");
        assert_eq!(states["R2"].state, "waived");
        drop(repo);
        drop(store);
        let list = operation(&call, "entry.list", json!({"node": TASK}));
        let reqs = operation(&call, "req.list", json!({"node": TASK}));
        let all = operation(&call, "req.list", json!({"all": true}));
        let pack = operation(&call, "pack.build", json!({"node": TASK}));
        for (i, state) in ["met", "waived"].into_iter().enumerate() {
            let entry = format!("R{}", i + 1);
            let request = json!({"node": TASK, "entry": entry});
            let show = operation(&call, "entry.show", request);
            assert_eq!(show["entry"]["state"], state);
            assert_eq!(list["entries"][i]["state"], state);
            assert_eq!(reqs["requirements"][i]["state"], state);
            assert_eq!(all["nodes"][0]["requirements"][i]["state"], state);
            let rows = &pack["requirements"][0]["requirements"];
            assert_eq!(rows[i]["state"], state);
        }
        // Receipt evidence is display-only. It never rebinds a verdict.
        let gate = operation(&call, "entry.gate", json!({"node": TASK}));
        assert_eq!(gate["failures"][0]["items"], json!(["R1", "R2"]));
        drop(call);
        crate::leases::graph::unbind();

        // A changed requirement loses its disposition independently.
        let changed = body(terms).replace("Save", "Drop").replace("todo", "done");
        s.put_on_graph(&changed);
        let call = s.call_as("worker");
        let list = operation(&call, "entry.list", json!({"node": TASK}));
        let reqs = operation(&call, "req.list", json!({"node": TASK}));
        assert_eq!(list["entries"][0]["state"], "unverified");
        assert_eq!(reqs["requirements"][0]["state"], "unverified");
        assert_eq!(reqs["requirements"][1]["state"], "waived");
        let pack = operation(&call, "pack.build", json!({"node": TASK}));
        let rows = &pack["requirements"][0]["requirements"];
        assert_eq!(rows[0]["state"], "unverified");
        assert_eq!(rows[1]["state"], "waived");
        drop(call);
        crate::leases::graph::unbind();
    }

    #[test]
    fn active_over_retired() {
        let s = Scratch::graph_ref();
        let terms = "\n# Requirements\n- R1 (retired): Old.\n- R1: Current.\n";
        s.put_on_graph(&body(terms));
        let call = s.call_as("worker");
        let list = operation(&call, "entry.list", json!({"node": TASK}));
        let entries = list["entries"].as_array().expect("rows");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["state"], "unverified");
        let retired = json!({"node": TASK, "state": "retired"});
        assert_eq!(
            operation(&call, "entry.list", retired)["entries"],
            json!([])
        );
        drop(call);
        crate::leases::graph::unbind();
    }

    fn assert_no_settlement(s: &Scratch) {
        let store = Store::open_for_repo(&s.0, mdkg_coord_sqlite::DEFAULT_TTL_MS).expect("store");
        let link = mdkg_coord_sqlite::ledger::NodeLink::of(TASK).expect("task");
        assert!(store.ledger_settles(&link).expect("settlements").is_empty());
    }

    #[test]
    fn ref_verdict_race() {
        let s = Scratch::graph_ref();
        let original = body("\n# Requirements\n- R1: Save it.\n");
        s.put_on_graph(&original);
        disposition(&s, "R1", "met");
        let call = s.claimed(false);
        let changed = original.replace("Save", "Drop");
        let report = done_between(&call, false, &|| s.put_on_graph(&changed));
        refused_stale(&report);
        assert_eq!(s.at_tip(), changed.trim_end());
        assert_no_settlement(&s);
        drop(call);
        crate::leases::graph::unbind();
    }

    #[test]
    fn local_verdict_race() {
        let s = Scratch::new();
        let id = "01918900-0000-7000-8000-0000000000d0";
        let config = json!({
            "schema_version": 3, "format_version": "0.7", "graph_id": id,
            "work": {"location": "local"}
        });
        std::fs::create_dir_all(s.0.join(".mdkg")).expect("graph");
        std::fs::write(s.0.join(".mdkg/config.json"), config.to_string()).expect("config");
        s.git(&["add", "-A"]);
        s.git(&["commit", "-qm", "graph"]);
        s.git(&[
            "worktree",
            "add",
            "-q",
            ".worktrees/graph",
            "-b",
            "mdkg-graph",
        ]);
        s.git(&["config", &format!("mdkg.graph.{id}.worktree"), "graph"]);
        let work = s.0.join(".git/mdkg/work/root");
        std::fs::create_dir_all(&work).expect("local work");
        let path = work.join(format!("{TASK}.md"));
        let original = body("\n# Requirements\n- R1: Save it.\n");
        std::fs::write(&path, &original).expect("task");
        disposition(&s, "R1", "waived");
        let call = s.claimed(false);
        let changed = original.replace("Save", "Drop");
        let report = done_between(&call, false, &|| {
            std::fs::write(&path, &changed).expect("concurrent edit");
        });
        refused_terms(&report);
        let text = std::fs::read_to_string(path).expect("local task");
        assert!(text.contains("Drop it.") && text.contains("status: done"));
        assert_no_settlement(&s);
    }

    #[test]
    fn typed_done_reason_is_listed() {
        let s = Scratch::checkout();
        let call = s.claimed(false);
        let reason = "Batch 60 landed and the gate passed.";
        let done = call.run_as::<_, DoneData>(
            "node.done",
            DoneRequest {
                target: TASK.into(),
                checkpoint: false,
                residual: None,
                at: None,
                reason: Some(reason.into()),
            },
        );
        assert_eq!(done.failure, None, "{:?}", done.diagnostics);
        let list = call.run(
            "entry.list",
            &crate::Request {
                op: "entry.list",
                body: json!({"node": [TASK]}),
            },
        );
        assert_eq!(list.failure, None, "{:?}", list.diagnostics);
        assert_eq!(list.data.expect("list")["done_reason"], reason);
    }

    #[test]
    fn a_change_to_the_node_after_dones_read_is_refused_and_kept_in_a_checkout() {
        let s = Scratch::checkout();
        let call = s.claimed(true);
        let file = s.0.join(rel());
        let changed = format!(
            "{}\n{NOTE}\n",
            std::fs::read_to_string(&file).expect("node")
        );
        let ino = std::cell::Cell::new(0);
        let report = done_between(&call, false, &|| {
            std::fs::write(&file, &changed).expect("edit");
            ino.set(inode(&file));
        });
        refused_stale(&report);
        // Untouched: the same bytes in the same file, never put back.
        assert_eq!(std::fs::read_to_string(&file).expect("node"), changed);
        assert_eq!(inode(&file), ino.get(), "the refusal rewrote the node");
        assert!(s.git(&["log", "-1", "--format=%s"]).ends_with("graph"));
        // Run again, done reads the node as it is now and keeps the change.
        let report = done_between(&call, false, &|| {});
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let text = s.git(&["show", &format!("HEAD:{}", rel())]);
        assert!(text.contains("status: done"), "{text}");
        assert!(text.contains(NOTE), "{text}");
        assert!(text.contains("# Ledger"), "{text}");
    }

    /// A node that can't be read under the lease is refused
    /// as changed, and left present and byte-identical: nothing put back
    /// over it or unlinked.
    #[test]
    fn an_unreadable_node_after_dones_read_is_refused_and_left_in_place() {
        use std::os::unix::fs::PermissionsExt as _;
        let s = Scratch::checkout();
        let call = s.claimed(true);
        let file = s.0.join(rel());
        let before = std::fs::read(&file).expect("node");
        let ino = inode(&file);
        let mode = |m: u32| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(m)).expect("mode")
        };
        let report = done_between(&call, false, &|| mode(0o000));
        mode(0o644);
        refused_stale(&report);
        assert_eq!(std::fs::read(&file).expect("present"), before);
        assert_eq!(inode(&file), ino, "the refusal replaced the node");
    }

    #[test]
    fn a_change_the_graph_ref_took_after_dones_read_is_refused_and_kept() {
        let s = Scratch::graph_ref();
        let call = s.claimed(true);
        let changed = body(&format!("\n{NOTE}\n"));
        let report = done_between(&call, false, &|| s.put_on_graph(&changed));
        refused_stale(&report);
        assert_eq!(s.at_tip(), changed.trim_end());
        // Run again, done reads the graph tip and keeps the change.
        let report = done_between(&call, false, &|| {});
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let text = s.at_tip();
        assert!(text.contains("status: done"), "{text}");
        assert!(text.contains(NOTE), "{text}");
        assert!(text.contains("# Ledger"), "{text}");
    }

    /// A node with no ledger is guarded too. A requirement
    /// the graph ref adds after done's read is refused, never marked done
    /// against the gate done judged without it; run again, the gate judges
    /// the requirement and refuses.
    #[test]
    fn a_requirement_added_after_dones_read_is_refused_and_judged_on_the_rerun() {
        let s = Scratch::graph_ref();
        let call = s.claimed(false);
        let changed = body("\n# Requirements\n\n- R1: The writer shall keep it.\n");
        let report = done_between(&call, false, &|| s.put_on_graph(&changed));
        refused_stale(&report);
        assert_eq!(s.at_tip(), changed.trim_end());
        let report = done_between(&call, false, &|| {});
        assert!(report.data.is_none(), "{:?}", report.diagnostics);
        assert_ne!(report.diagnostics[0].code, Code::GraphWriteStale);
        let text = s.at_tip();
        assert!(text.contains("status: todo"), "{text}");
        assert!(text.contains("R1: The writer shall keep it."), "{text}");
    }

    /// `--checkpoint` in ref mode writes the checkpoint in the
    /// edit's write session, so a refused edit publishes none, and the
    /// rerun publishes exactly one.
    #[test]
    fn a_refused_done_publishes_no_checkpoint() {
        let s = Scratch::graph_ref();
        let call = s.claimed(true);
        let changed = body(&format!("\n{NOTE}\n"));
        let report = done_between(&call, true, &|| s.put_on_graph(&changed));
        refused_stale(&report);
        assert_eq!(s.checkpoints(), Vec::<String>::new());
        let report = done_between(&call, true, &|| {});
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let id = report.data.and_then(|d| d.checkpoint).expect("checkpoint");
        let made = s.checkpoints();
        assert_eq!(made.len(), 1, "{made:?}");
        let checkpoint = s.git(&["show", &format!("{GRAPH}:{}", made[0])]);
        assert!(checkpoint.contains(&id), "{checkpoint}");
        assert!(s.at_tip().contains("status: done"));
    }
}
