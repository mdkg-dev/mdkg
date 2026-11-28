//! Renewal uses the same local and configured-authority behavior for every interface.

use std::path::Path;

use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{authority, inputs::Inputs, model::RenewData};
use crate::{Call, GraphRef, Report};

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RenewRequest {
    pub local_turn: Option<String>,
}

pub(crate) fn renew(call: &Call, req: &RenewRequest) -> Report<RenewData> {
    let inputs = match Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(e) => return crate::op::failed(e),
    };
    let mut notices = Vec::new();
    let mut report = report(
        call.root(),
        &inputs,
        req.local_turn.as_deref(),
        &mut notices,
    )
    .unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report.diagnostics.extend(authority::committed_key_warning(
        inputs.files(call.root()),
        call.env(),
    ));
    report
}

/// The same renewal for legacy internal callers, with edge inputs explicit.
pub fn report(
    root: &Path,
    inputs: &Inputs,
    local_turn: Option<&str>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<RenewData>, GraphError> {
    if let Some(scope) = local_turn {
        let name = scope.strip_prefix("run:").ok_or_else(|| {
            GraphError::usage(
                Code::UsageInvalidArguments,
                "--local-turn requires run:<actor>",
            )
        })?;
        mdkg_session::state::check_name(name).map_err(crate::agents::run_error)?;
        // Receiver holders have no authority-owned claims. This scoped
        // local heartbeat must never launch an external process: its
        // caller can cancel it at the verified run-lease deadline.
        return local(root, inputs, true, Some(scope), notices);
    }
    let repo = inputs.repo(root)?;
    // Roles and turns renew here, even when the authority can't be
    // found, trusted or reached; the rest renews through it, whatever
    // happened here.
    let authority = match authority::find(&repo, &inputs.env) {
        Ok(None) => return local(root, inputs, false, None, notices),
        Ok(Some(a)) => Ok(a),
        Err(e) => Err(e),
    };
    let local = local(root, inputs, true, None, notices);
    let delegated: Result<Report<RenewData>, GraphError> = authority.and_then(|a| {
        a.delegate(
            &repo.root,
            "renew",
            &[],
            &[("--as", Some(repo.actor(inputs.actor.clone())))],
        )
    });
    // Roles and turns not renewed here fail the command, whatever the
    // authority renewed: a launcher must never believe a turn renewed
    // that is running out.
    let (mine, local_diagnostics) = match local {
        Ok(r) => (r.data, r.diagnostics),
        Err(e) => {
            let mut failed = crate::op::failed(GraphError::new(
                e.kind,
                Diagnostic {
                    message: format!(
                        "your roles and turns couldn't be renewed here: {}",
                        e.diagnostic.message
                    ),
                    ..*e.diagnostic
                },
            ));
            let mut remote: Vec<Diagnostic> = match delegated {
                Ok(r) => {
                    let renewed: Vec<String> = r
                        .data
                        .iter()
                        .flat_map(|d| d.renewed.iter().map(|l| l.scope.clone()))
                        .collect();
                    let mut notes = r.diagnostics;
                    if !renewed.is_empty() {
                        notes.push(Diagnostic::warning(
                            Code::CoordAuthorityRemote,
                            format!(
                                "the lease authority renewed: {}",
                                crate::shown::shown(&renewed.join(", "))
                            ),
                        ));
                    }
                    notes
                }
                Err(a) => vec![*a.diagnostic],
            };
            for d in &mut remote {
                d.severity = Severity::Warning;
            }
            failed.diagnostics.extend(remote);
            return Ok(failed);
        }
    };
    let kept: Vec<String> = mine
        .iter()
        .flat_map(|d| d.renewed.iter().map(|l| l.scope.clone()))
        .collect();
    let kept_note = (!kept.is_empty()).then(|| {
        Diagnostic::warning(
            Code::CoordAuthorityRemote,
            format!(
                "your roles and turns were renewed here: {}",
                kept.join(", ")
            ),
        )
    });
    Ok(match delegated {
        Ok(mut report) if report.data.is_some() => {
            if let (Some(d), Some(mine)) = (report.data.as_mut(), mine) {
                d.renewed.extend(mine.renewed);
                d.expired.extend(mine.expired);
            }
            report.diagnostics.extend(local_diagnostics);
            report
        }
        Ok(mut report) => {
            report.diagnostics.extend(local_diagnostics);
            report.diagnostics.extend(kept_note);
            report
        }
        Err(e) => {
            let mut report = crate::op::failed(e);
            report.diagnostics.extend(local_diagnostics);
            report.diagnostics.extend(kept_note);
            report
        }
    })
}

fn local(
    root: &Path,
    inputs: &Inputs,
    named_only: bool,
    only_turn: Option<&str>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<RenewData>, GraphError> {
    let repo = inputs.repo(root)?;
    let actor = repo.actor(inputs.actor.clone());
    crate::mail::check_actor_mailbox(&actor, inputs.actor_named)?;
    let mut store = inputs.store(&repo, notices)?;
    super::engine::renew_local(
        &repo,
        &mut store,
        actor,
        inputs.env.session.as_deref(),
        named_only,
        only_turn,
        inputs.clock.now_ms,
    )
}
