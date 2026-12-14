//! Ask the holders blocking a node or path, preserving partial mail results.

use super::inputs::Inputs;
use super::model::{
    ClaimOptions, LeaseRecord, blocking_lease_term, is_path_lease, lease_record_in,
};
use super::paths::{Changes, clean_in_every_worktree, path_state};
use super::repo::is_named_scope;
use crate::store::store_error;
use crate::view::is_role_or_turn;
use crate::{Call, GraphRef, Report};
use mdkg_coord::{Lease, LeaseId};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub target: String,
    pub reason: String,
}

pub(crate) fn request(call: &Call, req: &Request) -> Report<LeaseRequestData> {
    let inputs = match Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(error) => return crate::op::failed(error),
    };
    if let Err(error) = inputs.admission.target("request", &req.target) {
        return crate::op::failed(error);
    }
    let mut notices = Vec::new();
    let mut report = lease_request_report(
        call.root(),
        &inputs,
        &req.target,
        &ClaimOptions::default(),
        &req.reason,
        &mut notices,
    )
    .unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    if let Ok(repo) = inputs.repo(call.root()) {
        report
            .diagnostics
            .extend(super::status::authority_notice(&repo, &inputs.env));
    }
    report
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LeaseRequestData {
    /// What was asked for, as a claim would lease it.
    pub scope: String,
    /// One request per lease in the way, each mailed to its holder.
    pub requests: Vec<LeaseRequestRecord>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LeaseRequestRecord {
    /// The lease in the way.
    pub lease: LeaseRecord,
    /// The `question` sent to its holder in the context
    /// `lease:<lease id>:<requester>`; for a lease the request released,
    /// the `notice` saying so, in the same context.
    pub sent: crate::mail::SendData,
    /// A non-waking `notice` copied to the requester's `reports_to`, unless
    /// the request released the lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied: Option<crate::mail::SendData>,
    /// Its holder has committed to every path it covers since claiming it
    /// and left nothing uncommitted there, as `status` judges it in the
    /// holder's worktree.
    pub committed: bool,
    /// The request released it for its holder, because it was
    /// `committed`: `sent` is the one notice telling the holder, nobody
    /// was copied, and the requester may claim it at once.
    pub released: bool,
}

/// Who `actor` reports to, as the committed agent definitions say: `None`
/// for an actor that isn't an agent.
fn reports_to(repo: &super::repo::Repo, actor: &str) -> Result<Option<String>, String> {
    use crate::agents::definition::{committed_records, records};
    let records = match &repo.mode {
        Some(mode) => mdkg_graph::graphref::authority_at(&repo.top, &mode.commit())
            .map_err(|e| e.to_string())
            .and_then(|found| records(&found).map_err(|e| e.to_string())),
        None => committed_records(&repo.root)
            .map(|(_, records)| records)
            .map_err(|e| e.to_string()),
    }?;
    Ok(records.get(actor).map(|record| record.reports_to.clone()))
}

/// A lease request for `target`, read as a claim with `opts` would read it.
pub(crate) fn lease_request_report(
    root: &Path,
    inputs: &Inputs,
    target: &str,
    opts: &ClaimOptions,
    reason: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<LeaseRequestData>, GraphError> {
    if reason.trim().is_empty() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a lease request needs a --reason",
        )
        .with_hint("say what you need it for, so its holder can decide"));
    }
    // A request isn't a claim: a node whose body is still the task
    // template reaches its holders, held or done (LEASEREQ-TEMPLATE).
    let (plan, template_body) = super::claim::resolve(root, inputs, target, opts, notices)?;
    // A store node's `node:` scope is a name too, but it holds a node
    // someone may need released: only a role or a turn is refused.
    if is_role_or_turn(&plan.scope) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a lease request takes a node or a path, not a role or a turn",
        )
        .with_hint("turns belong to the launcher; ask about a role by mail"));
    }
    let requester = plan.actor.clone();
    let mut store = inputs.store(&plan.repo, notices)?;
    let now = inputs.clock.now_ms;
    plan.repo.observe(&mut store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    // The leases a claim would be refused for: the node held under another
    // path, and every lease overlapping the scope that can't be held beside
    // one in the claim's mode.
    let mut blocking: Vec<&Lease> = Vec::new();
    let node_holder = plan.node_key.as_deref().and_then(|k| state.node_holder(k));
    for l in node_holder.into_iter().chain(state.blockers(
        &plan.scope,
        plan.mode,
        plan.branch.as_deref(),
    )) {
        if l.owner != requester && !blocking.iter().any(|b| b.id == l.id) {
            blocking.push(l);
        }
    }
    if blocking.is_empty() {
        // Nobody to ask, so a claim would be next: say what it refuses.
        let hint = if template_body {
            "replace the placeholders from the bundled task template first: \
             a claim refuses them"
                .to_string()
        } else {
            format!("claim it: `{BIN} claim {}`", plan.target)
        };
        return Err(GraphError::not_found(
            Code::CoordNoLease,
            format!("no one else's lease is in the way of {}", plan.label),
        )
        .with_hint(hint));
    }
    let mut diagnostics = Vec::new();
    let copy = match reports_to(&plan.repo, &requester) {
        Ok(to) => to,
        Err(_) => {
            diagnostics.push(
                Diagnostic::warning(
                    Code::ConfigUnreadable,
                    "your agent definition couldn't be read, so nobody you report to was copied",
                )
                .with_hint(format!("`{BIN} doctor` checks the setup")),
            );
            None
        }
    };
    let mut requests = Vec::new();
    let mut failed: Option<GraphError> = None;
    let mut changes = Changes::default();
    let mut tops = std::collections::HashMap::new();
    for l in blocking {
        let mut record = lease_record_in(&state, l);
        let to = vec![l.owner.clone()];
        // A path lease its holder has committed and left clean is the
        // common hold-up: the request releases it for its
        // holder, and tells the holder once.
        let committed = is_path_lease(l)
            && !is_named_scope(&l.scope)
            && path_state(
                &plan.repo,
                &requester,
                &state,
                l,
                now,
                &mut changes,
                &mut tops,
            )
            .committed;
        // One conversation per lease and asker: a mail context admits only
        // its members, so a second asker can't post into the first's.
        let context = lease_request_context(&l.id, &requester);
        // Released only where no worktree holds uncommitted work on it, the
        // owner's or another: a holder may have claimed from a worktree
        // named otherwise. The holder's notice goes first, so a notice
        // that can't be sent releases nothing (the holder is asked), and a
        // retried request sends no second one.
        if committed && clean_in_every_worktree(&plan.repo, l, &mut changes) {
            let released = plan.repo.committed_config().and_then(|config| {
                super::engine::release_committed_on_request(
                    &mut store,
                    l,
                    &plan.scope,
                    &requester,
                    reason,
                    &context,
                    &config,
                    now,
                )
            });
            match released {
                Ok(done) => {
                    let released = match done.released {
                        Ok(released) => {
                            record = lease_record_in(&state, &released);
                            true
                        }
                        // It ended meanwhile: nobody holds it now, and its
                        // holder's notice says it's free.
                        Err(e) => {
                            if let Some(ended) = store
                                .coordinator()
                                .ok()
                                .and_then(|now_state| now_state.lease(&l.id).cloned())
                            {
                                record = lease_record_in(&state, &ended);
                            }
                            let mut d = (*e.diagnostic).clone();
                            d.severity = Severity::Warning;
                            d.message = format!(
                                "{} ended before the request released it; its holder was told it's free: {}",
                                l.id, d.message
                            );
                            diagnostics.push(d);
                            false
                        }
                    };
                    // Nobody waits on it now: no question and no copy, one
                    // notice the holder reads at its next turn.
                    requests.push(LeaseRequestRecord {
                        lease: record,
                        sent: done.sent,
                        copied: None,
                        committed,
                        released,
                    });
                    continue;
                }
                // The notice couldn't be sent, so nothing was released: ask
                // as before.
                Err(e) => {
                    let mut d = (*e.diagnostic).clone();
                    d.severity = Severity::Warning;
                    d.message = format!(
                        "{} wasn't released on request (its holder's notice couldn't be sent), so its holder was asked: {}",
                        l.id, d.message
                    );
                    diagnostics.push(d);
                }
            }
        }
        let parts = question_parts(l, &plan.scope, &requester, reason, committed);
        let sent = match crate::mail::send_direct(
            &plan.repo,
            &requester,
            inputs.clock,
            crate::mail::DirectRequest {
                to,
                kind: "question",
                context: &context,
                parts: parts.clone(),
            },
            notices,
        ) {
            Ok(sent) => sent,
            // Mail already sent to other holders stands: say which lease
            // wasn't asked about, and go on.
            Err(e) => {
                let mut d = (*e.diagnostic).clone();
                d.severity = Severity::Warning;
                d.message = format!("{} wasn't asked about: {}", l.id, d.message);
                diagnostics.push(d);
                failed.get_or_insert(e);
                continue;
            }
        };
        diagnostics.extend(sent.diagnostics);
        let Some(sent) = sent.data else {
            continue;
        };
        let copied = if let Some(to) = copy.as_ref().filter(|c| **c != l.owner && **c != requester)
        {
            let mut parts = parts;
            parts.as_array_mut().expect("constructed parts").insert(0, serde_json::json!({
                "kind":"text",
                "text":"Lease request copy for visibility. The holder was asked directly; the original request follows."
            }));
            match crate::mail::send_direct(
                &plan.repo,
                &requester,
                inputs.clock,
                crate::mail::DirectRequest {
                    to: vec![to.clone()],
                    kind: mdkg_session::mail::NOTICE_KIND,
                    context: &context,
                    parts,
                },
                notices,
            ) {
                Ok(report) => {
                    diagnostics.extend(report.diagnostics);
                    report.data
                }
                Err(e) => {
                    let mut diagnostic = (*e.diagnostic).clone();
                    diagnostic.severity = Severity::Warning;
                    diagnostic.message = format!(
                        "the holder was asked, but the reports_to copy wasn't sent: {}",
                        diagnostic.message
                    );
                    diagnostics.push(diagnostic);
                    None
                }
            }
        } else {
            None
        };
        requests.push(LeaseRequestRecord {
            lease: record,
            sent,
            copied,
            committed,
            released: false,
        });
    }
    if requests.is_empty()
        && let Some(e) = failed
    {
        return Err(e);
    }
    let mut report = Report::ok(LeaseRequestData {
        scope: plan.scope.to_string(),
        requests,
    });
    report.diagnostics.extend(diagnostics);
    Ok(report)
}

fn question_parts(
    lease: &Lease,
    requested: &mdkg_coord::Scope,
    requester: &str,
    reason: &str,
    committed: bool,
) -> serde_json::Value {
    let ask = format!(
        "If you can, finish or commit what you're doing there and release it \
         (`{BIN} release <path>`); reply either way."
    );
    // Names and the reason are data: the text names neither.
    serde_json::json!([
        {
            "kind": "text",
            "text": format!(
                "Lease request: another actor needs {}, which your lease {} holds {}. \
                 The data part says who and why. {ask} \
                 Once you've committed your work there and left nothing \
                 uncommitted, the next request releases it for you.",
                crate::shown::shown(lease.scope.as_str()),
                lease.id,
                blocking_lease_term(lease)
            ),
        },
        {
            "kind": "data",
            "mediaType": "application/json",
            "data": {
                "kind": "lease_request",
                "lease": lease.id.to_string(),
                "path": lease.scope.to_string(),
                "requested": requested.to_string(),
                "requester": requester,
                "reason": reason,
                "committed": committed,
            },
        },
    ])
}

/// A clean, committed blocking lease whose holder notice and release can
/// execute atomically inside a fenced session transition transaction.
pub(crate) struct PreparedCleanRelease {
    pub lease: Lease,
    pub notice: mdkg_coord_sqlite::mail::Outgoing,
}

/// A blocking lease whose holder must be asked by mail inside a fenced
/// transaction (because it is uncommitted or cannot be released cleanly).
pub(crate) struct PreparedAsk {
    pub lease: Lease,
    pub question: mdkg_coord_sqlite::mail::Outgoing,
    pub copy: Option<mdkg_coord_sqlite::mail::Outgoing>,
}

/// Prepared read-only lease-request actions for a set of blocking leases.
pub(crate) struct PreparedBlockers {
    pub ack_grace_days: u32,
    pub clean_releases: Vec<PreparedCleanRelease>,
    pub asks: Vec<PreparedAsk>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Inputs for [`prepare_blocker_actions`].
pub(crate) struct BlockerPrep<'a> {
    pub repo: &'a super::repo::Repo,
    pub store: &'a mdkg_coord_sqlite::Store,
    pub state: &'a mdkg_coord::Coordinator,
    pub requested: &'a mdkg_coord::Scope,
    pub requester: &'a str,
    pub reason: &'a str,
    pub now: u64,
}

/// Inspects `blockers` read-only (git worktrees + committed config) and
/// prepares the exact mail messages and clean-release actions to run inside
/// a fenced SQLite transaction, writing nothing to the store.
pub(crate) fn prepare_blocker_actions(
    prep: &BlockerPrep<'_>,
    blockers: &[Lease],
) -> Result<PreparedBlockers, GraphError> {
    use crate::mail;
    use mdkg_coord_sqlite::mail::{Outgoing, To};
    use mdkg_session::mail::NOTICE_KIND;

    let BlockerPrep {
        repo,
        store,
        state,
        requested,
        requester,
        reason,
        now,
    } = *prep;
    let config = repo.committed_config()?;
    let ack_grace_days = mail::ack_grace_days(&config)?;
    let retention = mail::retention(&config)?;
    let human_hold_days = mail::human_hold_days(&config)?;
    crate::actor::check_actor(requester)?;
    mail::check_actor_mailbox(requester, true)?;
    let sender_mailboxes = mail::own_mailboxes(store, requester, now)?;

    let mut diagnostics = Vec::new();
    let copy_to = match reports_to(repo, requester) {
        Ok(to) => to,
        Err(_) => {
            diagnostics.push(
                Diagnostic::warning(
                    Code::ConfigUnreadable,
                    "your agent definition couldn't be read, so nobody you report to was copied",
                )
                .with_hint(format!("`{BIN} doctor` checks the setup")),
            );
            None
        }
    };

    let mut changes = Changes::default();
    let mut tops = std::collections::HashMap::new();
    let mut clean_releases = Vec::new();
    let mut asks = Vec::new();

    for l in blockers {
        let committed = is_path_lease(l)
            && !is_named_scope(&l.scope)
            && path_state(repo, requester, state, l, now, &mut changes, &mut tops).committed;
        let context = lease_request_context(&l.id, requester);
        if committed && clean_in_every_worktree(repo, l, &mut changes) {
            let notice = (|| -> Result<Outgoing, GraphError> {
                let parts =
                    super::engine::released_on_request_parts(l, requested, requester, reason);
                mail::check_body(&parts)?;
                mail::check_message_id(&context)?;
                mail::check_new_mailbox(&l.owner)?;
                let message_id = super::engine::released_on_request_id(&parts, l);
                mail::check_message_id(&message_id)?;
                Ok(Outgoing {
                    message_id,
                    context_id: Some(context.clone()),
                    kind: NOTICE_KIND.to_string(),
                    sender_mailboxes: sender_mailboxes.clone(),
                    sender: requester.to_string(),
                    via: None,
                    to: To::Mailboxes(vec![l.owner.clone()]),
                    reference_ids: Vec::new(),
                    parts,
                    retention,
                    human_hold_days,
                    now_ms: now,
                })
            })();
            match notice {
                Ok(notice) => {
                    clean_releases.push(PreparedCleanRelease {
                        lease: l.clone(),
                        notice,
                    });
                    continue;
                }
                Err(e) => {
                    let mut d = (*e.diagnostic).clone();
                    d.severity = Severity::Warning;
                    d.message = format!(
                        "{} wasn't released on request (its holder's notice couldn't be sent), so its holder was asked: {}",
                        l.id, d.message
                    );
                    diagnostics.push(d);
                }
            }
        }
        mail::check_new_mailbox(&l.owner)?;
        mail::check_message_id(&context)?;
        mail::not_an_import(&context)?;
        let parts = question_parts(l, requested, requester, reason, committed);
        mail::check_body(&parts)?;
        let question = Outgoing {
            message_id: mail::mint_id(now),
            context_id: Some(context.clone()),
            kind: "question".to_string(),
            sender_mailboxes: sender_mailboxes.clone(),
            sender: requester.to_string(),
            via: None,
            to: To::Mailboxes(vec![l.owner.clone()]),
            reference_ids: Vec::new(),
            parts: parts.clone(),
            retention,
            human_hold_days,
            now_ms: now,
        };
        let copy = copy_to
            .as_ref()
            .filter(|c| **c != l.owner && **c != requester)
            .and_then(|to| {
                mail::check_new_mailbox(to).ok()?;
                let mut copy_parts = parts;
                if let Some(arr) = copy_parts.as_array_mut() {
                    arr.insert(
                        0,
                        serde_json::json!({
                            "kind": "text",
                            "text": "Lease request copy for visibility. The holder was asked directly; the original request follows."
                        }),
                    );
                }
                mail::check_body(&copy_parts).ok()?;
                Some(Outgoing {
                    message_id: mail::mint_id(now),
                    context_id: Some(context),
                    kind: NOTICE_KIND.to_string(),
                    sender_mailboxes: sender_mailboxes.clone(),
                    sender: requester.to_string(),
                    via: None,
                    to: To::Mailboxes(vec![to.clone()]),
                    reference_ids: Vec::new(),
                    parts: copy_parts,
                    retention,
                    human_hold_days,
                    now_ms: now,
                })
            });
        asks.push(PreparedAsk {
            lease: l.clone(),
            question,
            copy,
        });
    }

    Ok(PreparedBlockers {
        ack_grace_days,
        clean_releases,
        asks,
        diagnostics,
    })
}

/// `lease:<lease id>:<requester>`, kept to what a message id allows: any
/// other character (an `@` a mailbox may hold) becomes `_`, and it's cut at
/// 128 characters.
fn lease_request_context(lease: &LeaseId, requester: &str) -> String {
    lease_request_context_of(&lease.to_string(), requester)
}

use crate::mail::lease_request_context_of;
