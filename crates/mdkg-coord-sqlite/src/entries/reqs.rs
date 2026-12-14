//! Requirement entries and residuals.

use super::gate::Containment;
use super::opening::open;
use super::rounds::{Starts, keep_delegation, repeated_ruling, with_delegation};
use super::rows::{Step, bad_transition, insert, load, load_all, plain, record, stamp, transition};
use super::rules::{check_req_id, check_text, full_oid, node_of, target};
use super::{
    Change, Changed, Entry, EntryError, EntryRef, Env, Kind, New, NodeFolder, ReqState,
    RequirementKey, TITLE_MAX,
};
use crate::ledger::NodeLink;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

/// Keep ambiguous terms distinct from a missing requirement before any
/// round comparison or change to the recorded verdict.
fn verdict_digest(
    node: &NodeLink,
    req: &str,
    op: &'static str,
    env: &dyn Env,
) -> Result<Option<String>, EntryError> {
    let digest = env.requirement_digest(node, req)?;
    if digest.as_deref() == Some("") {
        return Err(EntryError::StaleRequirement {
            entry: format!("{}#{req}", node.id),
            state: "duplicate".into(),
            op,
        });
    }
    Ok(digest)
}

pub(super) fn duplicate_hint(requirements: &[RequirementKey]) -> Option<String> {
    let ids: Vec<_> = requirements
        .iter()
        .filter(|r| r.digest.is_empty())
        .map(|r| r.id.as_str())
        .collect();
    (!ids.is_empty()).then(|| {
        format!(
            "For duplicate requirement ids ({}), remove or retire extra copies",
            ids.join(", ")
        )
    })
}

/// The actor judged the version sent out for review. Even a first
/// verdict must not bind to an edit made since that request.
pub(super) fn check_review_terms(
    round: &Entry,
    req: &str,
    op: &'static str,
    env: &dyn Env,
) -> Result<(), EntryError> {
    // A legacy round cannot establish the terms of an active requirement.
    let expected = round
        .data
        .get("requirement_digests")
        .and_then(|v| v.get(req))
        .and_then(Value::as_str);
    if verdict_digest(&round.node, req, op, env)?.as_deref() != expected {
        return Err(EntryError::StaleRequirement {
            entry: format!("{}#{req}", round.node.id),
            state: round.state.clone(),
            op,
        });
    }
    Ok(())
}

/// Opens requirement `req`'s entry on `node` as `unverified` if it has
/// none, then moves it to `state` (allowed transitions: `unverified` → `met` | `unmet` |
/// `waived`; `unmet` → `met` | `waived`; `met` → `unmet`).
#[allow(clippy::too_many_arguments)]
pub(super) fn req_change(
    tx: &Connection,
    node: &NodeLink,
    req: &str,
    state: ReqState,
    at: Option<String>,
    note: Option<String>,
    receipt: Option<&Value>,
    c: &Change<'_>,
    env: &dyn Env,
    out: &mut Vec<Changed>,
) -> Result<(), EntryError> {
    req_change_as(tx, node, req, state, at, note, receipt, false, c, env, out)
}

/// [`req_change`], where `restate` lets a reviewer's own verdict record
/// the state the requirement is already in: a second reviewer agreeing,
/// or a verdict at a later head (`review.verdict`).
#[allow(clippy::too_many_arguments)]
pub(super) fn req_change_as(
    tx: &Connection,
    node: &NodeLink,
    req: &str,
    state: ReqState,
    at: Option<String>,
    note: Option<String>,
    receipt: Option<&Value>,
    restate: bool,
    c: &Change<'_>,
    env: &dyn Env,
    out: &mut Vec<Changed>,
) -> Result<(), EntryError> {
    check_req_id(req)?;
    let digest = verdict_digest(node, req, c.op.action.name(), env)?;
    // The graph the requirement's node is in, as leases key it, so a
    // reader of one graph never takes another's state for a node UUID they
    // share.
    let graph = env.node_folder(node)?;
    let folder = match &graph {
        NodeFolder::In(f) => Some(f.clone()),
        NodeFolder::Any | NodeFolder::Nowhere => None,
    };
    let (mut e, created) = match load(tx, &node.uuid, req)? {
        Some(e) => (e, false),
        None => {
            let mut data = Map::new();
            data.insert("node".into(), node.id.clone().into());
            data.insert("opened".into(), stamp(c));
            if let Some(digest) = &digest {
                data.insert("requirement_digest".into(), digest.clone().into());
            }
            if let Some(f) = &folder {
                data.insert("graph_folder".into(), f.clone().into());
            }
            let e = Entry {
                node: node.clone(),
                id: req.to_string(),
                kind: Kind::Req,
                state: "unverified".into(),
                severity: None,
                slot: None,
                blocking: false,
                // The text stays in the node body (A28).
                title: req.to_string(),
                text: None,
                data,
                opened_ms: c.now_ms,
                updated_ms: c.now_ms,
            };
            insert(tx, &e)?;
            out.push(record(tx, &e, plain("open", None), c)?);
            (e, true)
        }
    };
    check_req_graph(&e, &graph, c)?;
    if !e.data.contains_key("graph_folder")
        && let Some(f) = folder
    {
        e.data.insert("graph_folder".into(), f.into());
    }
    let op = format!("req {}", state.as_str());
    let stale = e.requirement_digest() != digest.as_deref();
    let refused = |op| EntryError::StaleRequirement {
        entry: e.path(),
        state: e.state.clone(),
        op,
    };
    let repeated = !stale && (receipt.is_some() || restate) && e.state == state.as_str();
    if let Some(receipt) = receipt {
        // A message is evidence for exactly one version of the requirement.
        let previous = tx
            .query_row(
                "SELECT json_extract(l.record, '$.body.snapshot.requirement_digest')
                 FROM entry_events ev LEFT JOIN log l ON l.seq = ev.log_seq
                 WHERE ev.node_uuid = ?1 AND ev.entry_id = ?2 AND ev.op = 'review.receipt'
                   AND ev.message_id = ?3
                   AND json_extract(l.record, '$.body.snapshot.requirement_digest') IS NOT ?4
                 LIMIT 1",
                params![node.uuid, req, c.message, digest],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?;
        match previous {
            Some(None) => return Err(refused("review.receipt")),
            Some(Some(_)) => return Err(EntryError::BadOp("message".into())),
            None => {}
        }
        if repeated && e.data.get("review_receipt") == Some(receipt) {
            return Ok(());
        }
    } else if !created {
        // Check this actor's latest event even if someone else has already
        // disposed of the new terms, or the current entry itself is stale.
        let last = tx
            .query_row(
                "SELECT ev.op = 'req' AND ev.to_state IS ?4 AND ev.sha IS ?5 AND ev.note IS ?6,
                        json_extract(l.record, '$.body.snapshot.requirement_digest') IS ?7
                 FROM entry_events ev LEFT JOIN log l ON l.seq = ev.log_seq
                 WHERE ev.node_uuid = ?1 AND ev.entry_id = ?2 AND ev.actor = ?3
                 ORDER BY ev.seq DESC LIMIT 1",
                params![node.uuid, req, c.actor, state.as_str(), at, note, digest],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()?;
        match last {
            Some((true, false)) => {
                return Err(refused(if restate { "review.verdict" } else { "req" }));
            }
            Some((true, true)) if repeated => return Ok(()),
            _ => {}
        }
    }
    // A changed requirement admits any first disposition, even after
    // a waiver. Keep the actual previous state in the audit trail.
    let ok = stale
        || repeated
        || match state {
            ReqState::Met => matches!(e.state.as_str(), "unverified" | "unmet"),
            ReqState::Unmet => matches!(e.state.as_str(), "unverified" | "met"),
            ReqState::Waived => matches!(e.state.as_str(), "unverified" | "unmet"),
        };
    if !ok {
        return Err(bad_transition(&e, &op));
    }
    if stale {
        e.data.remove("verified");
        e.data.remove("attested");
        e.data.remove("delegated");
        e.data.remove("requirement_digest");
        if let Some(digest) = digest {
            e.data.insert("requirement_digest".into(), digest.into());
        }
    }
    if let Some(receipt) = receipt {
        e.data.insert("review_receipt".into(), receipt.clone());
    } else {
        e.data.remove("review_receipt");
    }
    match state {
        ReqState::Met => {
            e.data.insert(
                "verified".into(),
                json!({"sha": at, "by": receipt.and_then(|p| p["reviewer"].as_str()).unwrap_or(c.actor), "at": c.now_ms}),
            );
        }
        ReqState::Unmet => {
            e.data.remove("verified");
            // A review found it unmet again: whatever was attested of
            // its fix no longer stands (as a reopen drops a finding's).
            e.data.remove("attested");
        }
        ReqState::Waived => {}
    }
    keep_delegation(&mut e, c, created);
    let step = Step {
        at_sha: at,
        ..plain(
            if receipt.is_some() {
                "review.receipt"
            } else {
                "req"
            },
            note,
        )
    };
    out.push(transition(tx, &mut e, state.as_str(), step, c)?);
    Ok(())
}

/// The head requirement `e` was last judged unmet at: the SHA of its
/// latest `req` or `review.receipt` event to `unmet`, none when that
/// verdict named no head (or there is none).
pub(super) fn unmet_verdict_head(tx: &Connection, e: &Entry) -> Result<Option<String>, EntryError> {
    let sha: Option<Option<String>> = tx
        .query_row(
            "SELECT sha FROM entry_events
             WHERE node_uuid = ?1 AND entry_id = ?2 AND to_state = 'unmet'
               AND op IN ('req', 'review.receipt')
             ORDER BY seq DESC LIMIT 1",
            params![e.node.uuid, e.id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(sha.flatten())
}

/// Refuses a write to requirement `e` from graph `graph` when another graph's
/// node recorded it. Rows key on the node's UUID alone, so a requirement
/// another graph recorded is never written from this one: a folder that
/// differs, or a node whose graph can't be told, is refused, never written
/// across graphs.
pub(super) fn check_req_graph(
    e: &Entry,
    graph: &NodeFolder,
    c: &Change<'_>,
) -> Result<(), EntryError> {
    let Some(recorded) = e.data.get("graph_folder").and_then(Value::as_str) else {
        return Ok(());
    };
    let other = match graph {
        // Folders fold ASCII case, like lease keys: a case-only
        // difference on a case-sensitive filesystem is a residual.
        NodeFolder::In(f) => !f.eq_ignore_ascii_case(recorded),
        NodeFolder::Nowhere => true,
        NodeFolder::Any => false,
    };
    if other {
        return Err(EntryError::NotAllowed {
            class: c.class,
            op: format!("req on {}, which another graph's node recorded", e.id),
        });
    }
    Ok(())
}

/// Records a residual: a finding or an issue becomes `residual`; a
/// requirement `waived`, noted `residual: <reason>`; an open question
/// stays open and gains a `residual` issue that names it. The issue a
/// person's ruling already opened for the same entry and walk, when this
/// repeats it ([`repeated_ruling`]): its path, and nothing written.
#[allow(clippy::too_many_arguments)]
pub(super) fn residual(
    tx: &Connection,
    r: &EntryRef,
    reason: &str,
    at: Option<&str>,
    c: &Change<'_>,
    env: &dyn Env,
    out: &mut Vec<Changed>,
) -> Result<Option<String>, EntryError> {
    let node = node_of(r, c, env)?;
    if r.id.starts_with('R') {
        let note = format!("residual: {reason}");
        check_text(Some(&note))?;
        req_change(
            tx,
            &node,
            &r.id,
            ReqState::Waived,
            None,
            Some(note),
            None,
            c,
            env,
            out,
        )?;
        return Ok(None);
    }
    let mut e = load(tx, &node.uuid, &r.id)?
        .ok_or_else(|| EntryError::NotFound(format!("{}#{}", node.id, r.id)))?;
    match e.kind {
        Kind::Finding
            if matches!(
                e.state.as_str(),
                "open" | "reopened" | "fixed" | "rejected" | "disputed"
            ) => {}
        Kind::Issue if e.state == "open" => {
            let mut digests = Map::new();
            for id in e.requirement() {
                if let Some(digest) = env.requirement_digest(&node, &id)?
                    && !digest.is_empty()
                {
                    digests.insert(id, digest.into());
                }
            }
            if !digests.is_empty() {
                e.data.insert("requirement_digests".into(), digests.into());
            }
        }
        // A verified finding stays verified: the residual is an issue
        // naming it, bound to the verification it waives (V) and the
        // walk's final SHA at `at` (F), and it passes the gate only while
        // both still hold.
        Kind::Question | Kind::Finding
            if e.state == "open" && e.kind == Kind::Question
                || e.state == "verified" && e.kind == Kind::Finding =>
        {
            let mut extra = Map::new();
            if e.kind == Kind::Finding {
                let at = env.commit(at.ok_or_else(|| EntryError::BadOp("at".into()))?)?;
                let verified = e.verified_sha().unwrap_or_default().to_string();
                let not_covered = || EntryError::NotCovered {
                    entry: e.path(),
                    fix: e.fix_sha().unwrap_or_default().to_string(),
                    at: at.clone(),
                };
                let entries = load_all(tx, &node.uuid)?;
                let mut containment = Containment::new(&entries, &at, env, tx, Starts::AtGate)?;
                let (base, head, carried) =
                    containment.residual_scope(&e)?.ok_or_else(not_covered)?;
                let mut waiver = json!({
                    "entry": e.path(),
                    "verified": verified,
                    "head": head,
                    "base": base,
                });
                if carried {
                    waiver["at"] = at.into();
                }
                extra.insert("waives".into(), waiver);
            }
            let title = truncate(&format!("residual: {}", e.title), TITLE_MAX);
            let refs = vec![e.path()];
            let same = |i: &Entry| i.refs() == refs && i.data.get("waives") == extra.get("waives");
            if let Some(i) = repeated_ruling(tx, &node, Kind::Issue, &title, same, c)? {
                return Ok(Some(i.path()));
            }
            let new = New {
                title,
                text: Some(reason.to_string()),
                ..New::default()
            };
            let extra = with_delegation(extra, c);
            let (mut issue, ch) = open(tx, &node, Kind::Issue, "open", &new, refs, extra, c)?;
            out.push(ch);
            out.push(transition(
                tx,
                &mut issue,
                "residual",
                plain("residual", Some(reason.to_string())),
                c,
            )?);
            return Ok(None);
        }
        _ => return Err(bad_transition(&e, "residual")),
    }
    keep_delegation(&mut e, c, false);
    out.push(transition(
        tx,
        &mut e,
        "residual",
        plain("residual", Some(reason.to_string())),
        c,
    )?);
    Ok(None)
}

/// Records a walk residual ([`Action::ResidualWalk`](super::op::Action::ResidualWalk)): an issue on the
/// op's node, `residual` at once, whose `waives_walk` names the walk by
/// its base and final SHA and the paths it accepts. The gate re-checks
/// that no first-parent commit of the walk touched them, and accepts it
/// only for that walk and for paths it names. The issue a person's ruling
/// already opened for the same walk and paths, when this repeats it
/// ([`repeated_ruling`]): its path, and nothing written.
pub(super) fn residual_walk(
    tx: &Connection,
    range: &str,
    paths: &[String],
    reason: &str,
    c: &Change<'_>,
    env: &dyn Env,
    out: &mut Vec<Changed>,
) -> Result<Option<String>, EntryError> {
    let (base, head) = range
        .split_once("..")
        .filter(|(b, h)| full_oid(b) && full_oid(h))
        .ok_or_else(|| EntryError::BadOp("range".into()))?;
    if paths.is_empty() || paths.iter().any(|p| p.is_empty()) {
        return Err(EntryError::BadOp("paths".into()));
    }
    let node = target(c, env)?;
    let paths: BTreeSet<&String> = paths.iter().collect();
    let walk = json!({"base": base, "head": head, "paths": paths});
    let mut extra = Map::new();
    extra.insert("waives_walk".into(), walk);
    let title = truncate(
        &format!("residual: paths outside the walk {range}"),
        TITLE_MAX,
    );
    let same = |i: &Entry| i.data.get("waives_walk") == extra.get("waives_walk");
    if let Some(i) = repeated_ruling(tx, &node, Kind::Issue, &title, same, c)? {
        return Ok(Some(i.path()));
    }
    let new = New {
        title,
        text: Some(reason.to_string()),
        ..New::default()
    };
    let extra = with_delegation(extra, c);
    let (mut issue, ch) = open(tx, &node, Kind::Issue, "open", &new, Vec::new(), extra, c)?;
    out.push(ch);
    out.push(transition(
        tx,
        &mut issue,
        "residual",
        plain("residual", Some(reason.to_string())),
        c,
    )?);
    Ok(None)
}

/// `s` cut to at most `max` bytes, at a character boundary.
pub(super) fn truncate(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
