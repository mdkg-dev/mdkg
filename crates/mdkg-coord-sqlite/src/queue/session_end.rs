//! Abandonment cancels work targeting a session and reopens other work
//! claimed by it. Do both under the session writer's lock, with no queue
//! savepoint that could commit a partial release.

use super::*;

/// An orchestrator's resume handler. The queue subject is the exact session ID.
pub const RESUME_HANDLER: &str = "turn-resume";

#[derive(Default)]
pub(crate) struct Changes {
    pub cancelled: Vec<String>,
    pub reopened: Vec<String>,
}

pub(crate) fn abandon(
    conn: &Connection,
    actor: &str,
    session: &str,
    incarnation: u64,
    now_ms: u64,
) -> Result<Changes, StoreError> {
    let mut changes = Changes::default();
    if !present(conn)? {
        return Ok(changes);
    }
    upgrade(conn)?;
    let at = live(conn, now_ms)?;
    let pending: Vec<ItemRow> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS} FROM queue_items
             WHERE (handler = ?1 AND subject = ?2 AND state IN ('open','claimed'))
                OR (claim_session = ?2 AND state = 'claimed') ORDER BY pos"
        ))?;
        stmt.query_map(params![RESUME_HANDLER, session], item_row)?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut agents = BTreeMap::new();
    for mut item in pending {
        let from;
        if item.handler == RESUME_HANDLER && item.subject == session {
            // A stranded claim is logically open. Drop its expired holder
            // before recording cancellation. Live claims retain attribution.
            item = view(item, &at);
            from = item.state;
            item.state = ItemState::Cancelled;
            item.reason = Some("abandoned".into());
            item.ended_ms = Some(now_ms);
            changes.cancelled.push(item.item_id.clone());
        } else {
            from = item.state;
            reopen(&mut item);
            changes.reopened.push(item.item_id.clone());
        }
        item.updated_ms = now_ms;
        save(conn, &item)?;
        let seq = record(conn, actor, &item, Some(from), incarnation)?;
        agents.insert(agent_key(&item.agent).to_owned(), seq);
    }
    refresh(conn, &agents, &at, now_ms)?;
    Ok(changes)
}
