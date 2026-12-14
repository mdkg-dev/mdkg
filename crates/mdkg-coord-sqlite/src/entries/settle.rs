//! Settling a done node: the settlement record and the findings it imports.

use super::gate::{Gate, evaluate_gate};
use super::opening::{open, second_finding};
use super::rounds::complete_round;
use super::rows::{load_all, update};
use super::{
    Change, Class, Entry, EntryError, Env, Kind, New, RequirementKey, ReviewImportEvidence,
    Verdict, ms, reply,
};
use crate::ledger::NodeLink;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

/// What a node's settle checks and records.
#[derive(Debug, Clone, Copy)]
pub struct Settle<'a> {
    pub node: &'a NodeLink,
    /// The active requirements of the revision being settled.
    pub requirements: &'a [RequirementKey],
    /// The HEAD the gate checks, a full SHA.
    pub at: &'a str,
    /// The digest of the node file's [`node_revision_text`](super::section::node_revision_text).
    pub revision: &'a str,
    /// The changeset the mark settles (git work); none in local work.
    pub changeset: Option<&'a str>,
    /// The caller's reason for completing the node.
    pub reason: Option<&'a str>,
}

/// Why a settle wrote nothing.
#[derive(Debug)]
pub enum SettleError {
    /// The gate failed inside the settling transaction: `done` refuses
    /// with `entry.gate_failed`.
    Gate(Box<Gate>),
    Entry(EntryError),
}

impl From<EntryError> for SettleError {
    fn from(e: EntryError) -> Self {
        Self::Entry(e)
    }
}

impl From<rusqlite::Error> for SettleError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Entry(e.into())
    }
}

impl std::fmt::Display for SettleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gate(g) => write!(f, "the gate fails ({} conditions)", g.failures.len()),
            Self::Entry(e) => e.fmt(f),
        }
    }
}

/// The settle entry point: run inside the settling transaction (the mark's
/// in git work, `complete_local`'s in local work), it evaluates the gate
/// over the entries this transaction reads, conditions 1 to 4 at
/// `settle.at`, and when it passes appends the `ledger.settle` record
/// `{node, upto, mail_upto, at, revision, range, changeset, entries,
/// requirements, landings, residue}`, `reason` when supplied, and `waived` when a walk residual
/// accepted paths of `range`. When it fails it writes nothing and the caller
/// rolls its transaction back. Every graph writer calls this, and nothing
/// else stands in for it.
pub fn settle_in(
    tx: &Connection,
    actor: &str,
    settle: &Settle<'_>,
    env: &dyn Env,
) -> Result<Gate, SettleError> {
    crate::store::check_mail_schema(tx).map_err(EntryError::from)?;
    let entries = load_all(tx, &settle.node.uuid)?;
    let top: Option<i64> = tx.query_row(
        "SELECT MAX(seq) FROM entry_events WHERE node_uuid = ?1",
        params![settle.node.uuid],
        |r| r.get(0),
    )?;
    let upto = top.map(ms).unwrap_or(0);
    let gate = evaluate_gate(
        &entries,
        settle.requirements,
        settle.at,
        upto,
        env,
        tx,
        super::rounds::Starts::AtGate,
    )?;
    if !gate.ok() {
        return Err(SettleError::Gate(Box::new(gate)));
    }
    let mail: Option<i64> = tx.query_row("SELECT MAX(seq) FROM msg_messages", [], |r| r.get(0))?;
    let listed: Vec<Value> = entries
        .iter()
        .filter(|e| e.kind != Kind::Req)
        .map(|e| {
            json!({
                "id": e.id,
                "kind": e.kind.as_str(),
                "state": e.state,
                "severity": e.severity,
                "sha": e.verified_sha().or_else(|| e.fix_sha()),
                "title_digest": crate::log::text_digest(&e.title),
            })
        })
        .collect();
    let mut requirements: Vec<Value> = settle
        .requirements
        .iter()
        .map(|r| {
            let e = entries.iter().find(|e| r.matches(e));
            json!({
                "id": r.id,
                "requirement_digest": r.digest,
                "state": e.map_or("unverified", |e| e.state.as_str()),
                "sha": e.and_then(|e| e.get_str("at").or_else(|| e.verified_sha())),
            })
        })
        .collect();
    for e in &entries {
        if let Some(status) = e.historical_status(settle.requirements) {
            requirements.push(json!({
                "id": e.id,
                "status": status,
                "state": e.state,
                "requirement_digest": e.requirement_digest(),
                "sha": e.get_str("at").or_else(|| e.verified_sha()),
            }));
        }
    }
    let mut body = Map::new();
    body.insert("node".into(), settle.node.id.clone().into());
    body.insert("upto".into(), upto.into());
    body.insert("mail_upto".into(), json!(mail.map(ms)));
    body.insert("at".into(), settle.at.into());
    body.insert("revision".into(), settle.revision.into());
    if let Some(reason) = settle.reason {
        body.insert("reason".into(), reason.into());
    }
    body.insert(
        "range".into(),
        gate.range
            .as_ref()
            .map_or(Value::Null, |(b, h)| json!({"base": b, "head": h})),
    );
    body.insert("changeset".into(), json!(settle.changeset));
    body.insert("entries".into(), listed.into());
    body.insert("requirements".into(), requirements.into());
    if !gate.waived.is_empty() {
        body.insert("waived".into(), json!(gate.waived));
    }
    // The record keeps the task's landings and the residue a walk residual
    // accepted, each listed even when empty.
    body.insert("landings".into(), json!(gate.landings));
    body.insert("residue".into(), json!(gate.residue));
    if !gate.attested.is_empty() {
        body.insert("attested".into(), json!(gate.attested));
    }
    crate::log::append(
        tx,
        actor,
        "ledger.settle",
        vec![mdkg_log::record::node_ref(&settle.node.id)],
        body,
    )
    .map_err(EntryError::from)?;
    Ok(gate)
}

/// The latest `ledger.settle` record bodies for `node`, newest first.
pub fn settle_records(conn: &Connection, node: &NodeLink) -> Result<Vec<Value>, EntryError> {
    let subject = mdkg_log::record::node_ref(&node.id);
    let mut out = Vec::new();
    visit_settle_records(conn, |record| {
        let ours = record
            .get("subject")
            .and_then(Value::as_array)
            .is_some_and(|s| s.iter().any(|v| v.as_str() == Some(subject.as_str())));
        if ours && let Some(body) = record.get("body") {
            out.push(body.clone());
        }
    })?;
    Ok(out)
}

/// Visit settle records newest first using the log's settlement index.
pub(super) fn visit_settle_records(
    conn: &Connection,
    mut visit: impl FnMut(Value),
) -> Result<(), EntryError> {
    let mut stmt = conn.prepare(
        "SELECT record FROM log WHERE instr(record, '\"ledger.settle\"') > 0 ORDER BY seq DESC",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        let record: Value = serde_json::from_str(&row?)?;
        if record.get("kind").and_then(Value::as_str) == Some("ledger.settle") {
            visit(record);
        }
    }
    Ok(())
}

/// The findings an imported non-clean reply (verdict `stated`, text `text`)
/// lists, recorded on round `e`'s node as its reviewer, and then the
/// reviewer's completion of `e` at `head` with verdict `findings`, by the
/// launcher as a clean import's is. One finding per `F<n>` line
/// ([`reply::findings`]), opened by the reviewer (a repeat of an open finding
/// seconds it, as the reviewer's own `add` would, with the same provenance
/// appended to its `seconds`) and marked
/// `recorded: {via: import, message, ...}`; the round's import record maps
/// each `F<n>` to its entry.
///
/// All or nothing: a finding the ledger refuses rolls every finding and
/// the completion back, and the import record names it (`findings.refused`)
/// with the reason. Nothing completes either for a reply that lists no
/// `F<n>` line. A store failure fails the import.
#[allow(clippy::too_many_arguments)]
pub(super) fn import_findings(
    tx: &Connection,
    e: &mut Entry,
    proof: &ReviewImportEvidence<'_>,
    stated: &str,
    text: &str,
    head: &str,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<(), EntryError> {
    let listed = reply::findings(text, stated);
    let outcome = if listed.is_empty() {
        json!({"refused": {"reason": "the reply lists no F<n> finding"}})
    } else {
        let before = e.clone();
        tx.execute_batch("SAVEPOINT import_findings")?;
        match record_findings(tx, e, proof, &listed, head, c, env) {
            Ok(()) => {
                tx.execute_batch("RELEASE import_findings")?;
                return Ok(());
            }
            Err((label, err)) => {
                tx.execute_batch("ROLLBACK TO import_findings; RELEASE import_findings")?;
                let Some(code) = err.code() else {
                    return Err(err);
                };
                *e = before;
                json!({"refused": {"finding": label, "code": code, "reason": err.to_string()}})
            }
        }
    };
    if let Some(record) = e
        .data
        .get_mut("review_imports")
        .and_then(|m| m.get_mut(proof.message))
    {
        record["findings"] = outcome;
    }
    update(tx, e)
}

/// [`import_findings`]'s writes, inside its savepoint: each of `listed`
/// as the reviewer, then the completion. A refusal names the `F<n>` it
/// came on, none for the completion's.
fn record_findings(
    tx: &Connection,
    e: &mut Entry,
    proof: &ReviewImportEvidence<'_>,
    listed: &[reply::ReplyFinding],
    head: &str,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<(), (Option<String>, EntryError)> {
    let reviewer = Change {
        actor: proof.reviewer,
        class: Class::Reviewer,
        node: None,
        ..*c
    };
    let mut opened = Vec::new();
    for f in listed {
        let fail = |err| (Some(f.label.clone()), err);
        let new = New {
            title: f.title.clone(),
            text: Some(f.text.clone()),
            severity: Some(f.severity.clone()),
            ..New::default()
        };
        let mut record = json!({"label": f.label});
        let provenance = json!({"via": "import", "message": proof.message, "round": e.id,
            "launcher": proof.launcher, "label": f.label});
        let mut seconds = provenance.clone();
        seconds["by"] = proof.reviewer.into();
        if let Some((seconded, _)) =
            second_finding(tx, &e.node, &new, Some(seconds), &reviewer).map_err(fail)?
        {
            record["entry"] = seconded.id.into();
            record["seconded"] = true.into();
        } else {
            let mut extra = Map::new();
            extra.insert("recorded".into(), provenance);
            let (finding, _) = open(
                tx,
                &e.node,
                Kind::Finding,
                "open",
                &new,
                Vec::new(),
                extra,
                &reviewer,
            )
            .map_err(fail)?;
            record["entry"] = finding.id.into();
        }
        opened.push(record);
    }
    if let Some(import) = e
        .data
        .get_mut("review_imports")
        .and_then(|m| m.get_mut(proof.message))
    {
        import["findings"] = json!({"opened": opened});
    }
    let record = json!({
        "reviewer": proof.reviewer,
        "by": proof.launcher,
        "verdict": Verdict::Findings.as_str(),
        "at": proof.now_ms,
        "message": proof.message,
    });
    complete_round(
        tx,
        e,
        proof.reviewer,
        record,
        head,
        &Default::default(),
        c,
        env,
    )
    .map_err(|err| (None, err))?;
    Ok(())
}
