//! Entry rows and their records: loading and storing an entry, and the
//! one `entry_events` row and log record each change writes.

use super::op::Action;
use super::rules::{node_of, target};
use super::{Change, Changed, Entry, EntryError, Env, Kind, NodeFolder, ms, sql};
use crate::ledger::NodeLink;
use crate::store::StoreError;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

/// Reads one entry.
pub(super) fn load(
    conn: &Connection,
    node_uuid: &str,
    id: &str,
) -> Result<Option<Entry>, EntryError> {
    let row = conn
        .query_row(
            "SELECT entry_id, kind, state, severity, slot, blocking, title, text, data,
                    opened_ms, updated_ms
             FROM entries WHERE node_uuid = ?1 AND entry_id = ?2",
            params![node_uuid, id],
            |r| row_of(node_uuid, r),
        )
        .optional()?;
    row.transpose()
}

type RowResult = Result<Entry, EntryError>;

pub(super) fn row_of(node_uuid: &str, r: &rusqlite::Row<'_>) -> rusqlite::Result<RowResult> {
    let id: String = r.get(0)?;
    let kind: String = r.get(1)?;
    let data: String = r.get(8)?;
    let build = || -> RowResult {
        let data: Map<String, Value> = match serde_json::from_str(&data)? {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let node_id = data
            .get("node")
            .and_then(Value::as_str)
            .unwrap_or(node_uuid)
            .to_string();
        Ok(Entry {
            node: NodeLink {
                uuid: node_uuid.to_string(),
                id: node_id,
            },
            kind: Kind::parse(&kind).ok_or_else(|| {
                EntryError::Store(StoreError::BadMeta(format!("entry {id} has kind {kind}")))
            })?,
            id: id.clone(),
            state: r.get(2)?,
            severity: r.get(3)?,
            slot: r.get(4)?,
            blocking: r.get::<_, i64>(5)? != 0,
            title: r.get(6)?,
            text: r.get(7)?,
            data,
            opened_ms: ms(r.get(9)?),
            updated_ms: ms(r.get(10)?),
        })
    };
    Ok(build())
}

/// Every entry on a node, by kind letter and number.
pub(super) fn load_all(conn: &Connection, node_uuid: &str) -> Result<Vec<Entry>, EntryError> {
    let mut stmt = conn.prepare(
        "SELECT entry_id, kind, state, severity, slot, blocking, title, text, data,
                opened_ms, updated_ms
         FROM entries WHERE node_uuid = ?1
         ORDER BY substr(entry_id, 1, 1), CAST(substr(entry_id, 2) AS INTEGER)",
    )?;
    let rows = stmt.query_map(params![node_uuid], |r| row_of(node_uuid, r))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

/// The next id for `kind` on a node: its highest number plus one. Entries
/// are never deleted, so a number is never reused.
pub(super) fn next_id(tx: &Connection, node_uuid: &str, kind: Kind) -> Result<String, EntryError> {
    let letter = kind.letter().to_string();
    let top: Option<i64> = tx.query_row(
        "SELECT MAX(CAST(substr(entry_id, 2) AS INTEGER)) FROM entries
         WHERE node_uuid = ?1 AND substr(entry_id, 1, 1) = ?2",
        params![node_uuid, letter],
        |r| r.get(0),
    )?;
    Ok(format!("{letter}{}", top.unwrap_or(0) + 1))
}

pub(super) fn insert(tx: &Connection, e: &Entry) -> Result<(), EntryError> {
    tx.execute(
        "INSERT INTO entries (node_uuid, entry_id, kind, state, severity, slot, blocking, title,
                              text, data, opened_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            e.node.uuid,
            e.id,
            e.kind.as_str(),
            e.state,
            e.severity,
            e.slot,
            i64::from(e.blocking),
            e.title,
            e.text,
            serde_json::to_string(&e.data)?,
            sql(e.opened_ms),
            sql(e.updated_ms),
        ],
    )?;
    Ok(())
}

pub(super) fn update(tx: &Connection, e: &Entry) -> Result<(), EntryError> {
    tx.execute(
        "UPDATE entries SET state = ?3, data = ?4, updated_ms = ?5, severity = ?6
         WHERE node_uuid = ?1 AND entry_id = ?2",
        params![
            e.node.uuid,
            e.id,
            e.state,
            serde_json::to_string(&e.data)?,
            sql(e.updated_ms),
            e.severity,
        ],
    )?;
    Ok(())
}

/// What one transition records, besides the entry after it.
pub(super) struct Step<'a> {
    pub(super) op: &'a str,
    pub(super) from: Option<String>,
    /// The commit the op is about: a fix's SHA.
    pub(super) sha: Option<String>,
    /// The commit it was checked at: a verify's, reopen's or req's `at`.
    pub(super) at_sha: Option<String>,
    pub(super) note: Option<String>,
    /// The exact `--path` arguments given on an explicit `fix`/`supersede` op
    /// (`Some(vec![])` when none were passed), kept in the `entry.change` log
    /// body so idempotent retry matching never confuses inherited scope with
    /// the latest request's own arguments.
    pub(super) fix_paths: Option<Vec<String>>,
}

/// Writes one transition's `entry_events` row and its log record, and
/// links the two by `log_seq`.
pub(super) fn record(
    tx: &Connection,
    e: &Entry,
    step: Step<'_>,
    c: &Change<'_>,
) -> Result<Changed, EntryError> {
    let subject = vec![
        mdkg_log::record::node_ref(&e.node.id),
        format!("entry:{}#{}", e.node.uuid, e.id),
    ];
    let (kind, body) = match &step.from {
        None => (
            "entry.open",
            json!({
                "entry": e.id,
                "node": e.node.id,
                "op": "open",
                "to": e.state,
                "snapshot": e.snapshot(),
                "message": c.message,
                "turn": c.turn,
            }),
        ),
        Some(from) => (
            "entry.change",
            json!({
                "entry": e.id,
                "node": e.node.id,
                "op": step.op,
                "from": from,
                "to": e.state,
                "sha": step.sha,
                "at_sha": step.at_sha,
                "snapshot": e.snapshot(),
                "message": c.message,
                "turn": c.turn,
                "note_digest": step.note.as_deref().map(crate::log::text_digest),
            }),
        ),
    };
    let mut body = match body {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if let Some(fix_paths) = step.fix_paths {
        body.insert("fix_paths".into(), json!(fix_paths));
    }
    let (log_seq, _) = crate::log::append(tx, c.actor, kind, subject, body)?;
    tx.execute(
        "INSERT INTO entry_events (node_uuid, entry_id, op, from_state, to_state, actor, at_ms,
                                   sha, message_id, turn_id, note, log_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            e.node.uuid,
            e.id,
            if step.from.is_none() { "open" } else { step.op },
            step.from,
            e.state,
            c.actor,
            sql(c.now_ms),
            step.sha.or(step.at_sha),
            c.message,
            c.turn,
            step.note,
            sql(log_seq),
        ],
    )?;
    Ok(Changed {
        node: e.node.clone(),
        id: e.id.clone(),
        op: if step.from.is_none() {
            "open".into()
        } else {
            step.op.into()
        },
        from: step.from,
        to: e.state.clone(),
        log_seq,
    })
}

/// `{by, at, message, turn}`, the shape of an entry's transition fields.
pub(super) fn stamp(c: &Change<'_>) -> Value {
    json!({"by": c.actor, "at": c.now_ms, "message": c.message, "turn": c.turn})
}

/// The node an op is about, for its actor's class: the entry's node for
/// an op on an entry, else the op's or the implied node.
pub(super) fn op_node(c: &Change<'_>, env: &dyn Env) -> Result<NodeLink, EntryError> {
    use Action::*;
    let entry = match &c.op.action {
        Fix { entry, .. }
        | Verify { entry, .. }
        | Attest { entry, .. }
        | Reopen { entry, .. }
        | Reject { entry, .. }
        | Dispute { entry, .. }
        | Residual { entry, .. }
        | Outdated { entry, .. }
        | Duplicate { entry, .. }
        | Answer { entry, .. }
        | Close { entry }
        | Confirm { entry }
        | Withdraw { entry }
        | Resolve { entry }
        | Move { entry, .. } => Some(entry),
        Decide { entry, .. } => entry.as_ref(),
        ReviewComplete { round, .. } | ReviewWithdraw { round, .. } => Some(round),
        Add { .. }
        | AttestNew { .. }
        | Propose(_)
        | Req { .. }
        | ReviewReceipt { .. }
        | ReviewFinding(_)
        | ReviewVerdict { .. }
        | ResidualWalk { .. } => None,
    };
    match entry {
        Some(r) => node_of(r, c, env),
        None => target(c, env),
    }
}

/// Whether a lease's node is `node`: by id, or by UUID after a retype, within
/// `folder`, the node folder of the graph holding `node` (a lease key is
/// `<folder>#<id>`), so a lease on a node of another graph sharing the
/// coordinator never counts. [`NodeFolder::Any`] (an env that reads no graph)
/// matches on the id alone; [`NodeFolder::Nowhere`] matches nothing.
pub(super) fn lease_on(lease: &mdkg_coord::Lease, node: &NodeLink, folder: &NodeFolder) -> bool {
    let Some(key) = lease.node.as_deref() else {
        return false;
    };
    let id = match (folder, key.rsplit_once('#')) {
        (NodeFolder::Nowhere, _) => return false,
        (NodeFolder::Any, Some((_, id))) => id,
        (NodeFolder::Any, None) => key,
        (NodeFolder::In(folder), Some((f, id))) if f.eq_ignore_ascii_case(folder) => id,
        (NodeFolder::In(_), _) => return false,
    };
    id.eq_ignore_ascii_case(&node.id)
        || id
            .to_ascii_lowercase()
            .ends_with(&format!("-{}", node.uuid.to_ascii_lowercase()))
}

pub(super) fn bad_transition(e: &Entry, op: &str) -> EntryError {
    EntryError::BadTransition {
        entry: e.path(),
        state: e.state.clone(),
        op: op.to_string(),
    }
}

/// Moves `e` to `to`, records it, and returns what changed.
pub(super) fn transition(
    tx: &Connection,
    e: &mut Entry,
    to: &str,
    step: Step<'_>,
    c: &Change<'_>,
) -> Result<Changed, EntryError> {
    let step = Step {
        from: Some(e.state.clone()),
        ..step
    };
    e.state = to.to_string();
    e.updated_ms = c.now_ms;
    update(tx, e)?;
    record(tx, e, step, c)
}

pub(super) fn plain<'a>(op: &'a str, note: Option<String>) -> Step<'a> {
    Step {
        op,
        from: None,
        sha: None,
        at_sha: None,
        note,
        fix_paths: None,
    }
}
