//! Thread and channel pages in the caller's read snapshot.

use std::collections::HashMap;

use rusqlite::{Transaction, params};
use serde_json::Value;

use super::{MESSAGE_COLUMNS, MailError, Message, Page, heads, hydrate, ms, sql_ms};

/// One page of messages whose `column` (context_id or room) is `value`,
/// oldest first, with their node bindings from the same snapshot.
pub(super) fn page_of(
    tx: &Transaction<'_>,
    column: &str,
    value: &str,
    page: Page,
) -> Result<Vec<Message>, MailError> {
    let order = if page.newest { "DESC" } else { "ASC" };
    let sql = format!(
        "SELECT {MESSAGE_COLUMNS} FROM msg_messages m LEFT JOIN msg_bodies b ON b.seq = m.seq
         WHERE m.{column} = ?1 AND m.seq > ?3 ORDER BY m.seq {order} LIMIT ?2"
    );
    let mut stmt = tx.prepare(&sql)?;
    let cap = page
        .limit
        .map_or(-1, |l| i64::try_from(l).unwrap_or(i64::MAX));
    let mut messages =
        heads(&mut stmt.query(params![value, cap, sql_ms(page.after.unwrap_or(0))])?)?;
    hydrate(tx, &mut messages)?;
    hydrate_nodes(tx, &mut messages)?;
    if page.newest {
        messages.reverse();
    }
    Ok(messages)
}

fn hydrate_nodes(tx: &Transaction<'_>, messages: &mut [Message]) -> Result<(), MailError> {
    if messages.is_empty() {
        return Ok(());
    }
    let seqs = Value::from(messages.iter().map(|m| m.seq).collect::<Vec<_>>()).to_string();
    let mut stmt = tx.prepare_cached(
        "SELECT seq, node_id FROM msg_links
         WHERE seq IN (SELECT value FROM json_each(?1)) AND entry = ''
         ORDER BY seq, rowid",
    )?;
    let mut rows = stmt.query(params![seqs])?;
    let mut nodes: HashMap<u64, Vec<String>> = HashMap::new();
    while let Some(row) = rows.next()? {
        nodes.entry(ms(row.get(0)?)).or_default().push(row.get(1)?);
    }
    for message in messages {
        message.nodes = nodes.remove(&message.seq).unwrap_or_default();
    }
    Ok(())
}
