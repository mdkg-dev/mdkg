//! Inbox selection, level-triggered unacked lookup, and urgent-first ordering.

use rusqlite::params;
use serde_json::Value;

use super::{
    ANSWER_REFS_SQL, Inbox, InboxQuery, MESSAGE_COLUMNS, MailError, heads, hydrate, ms,
    read_mailboxes_on, sql_ms,
};
use crate::store::Store;

/// Candidate SQL for one mailbox (`?1..=?6`: mailbox, room, unanswered, thread,
/// reply_to, signal; `?7..=?8`: after, all when `!level_unacked || all`).
pub(super) fn inbox_select(unparked: bool, level_unacked: bool, all: bool) -> String {
    let scope = if level_unacked && !all {
        "d.state = 'delivered'"
    } else {
        "d.seq > ?7 AND (?8 OR d.state = 'delivered')"
    };
    let parked = if unparked {
        "AND NOT EXISTS (SELECT 1 FROM msg_parked p WHERE p.mailbox = d.mailbox AND p.seq = d.seq)"
    } else {
        ""
    };
    format!(
        "SELECT DISTINCT d.seq, m.kind, m.room IS NOT NULL, m.sender
        FROM msg_deliveries d JOIN msg_messages m ON m.seq = d.seq
        WHERE d.mailbox = ?1 AND {scope}
          AND (?2 IS NULL OR m.room = ?2)
          AND (NOT ?3 OR (m.kind IN ('question', 'decision') AND m.message_id NOT IN (
              SELECT message_id FROM ({ANSWER_REFS_SQL})
          )))
          AND (?4 IS NULL OR m.context_id = ?4)
          AND (?5 IS NULL OR EXISTS (SELECT 1 FROM json_each(m.reference_ids) r
                                     WHERE r.type = 'text' AND r.value = ?5))
          AND (?6 IS NULL OR m.kind = 'note' AND EXISTS (
              SELECT 1 FROM msg_bodies b, json_each(b.parts) part
              WHERE b.seq = m.seq
                AND json_type(part.value, '$.data.payload') IS NOT NULL
                AND json_extract(part.value, '$.kind') = 'data'
                AND json_type(part.value, '$.data.name') = 'text'
                AND json_extract(part.value, '$.data.name') = ?6
                AND json_type(part.value, '$.data.version') = 'integer'))
          {parked}"
    )
}

impl Store {
    pub(super) fn inbox_from_resolved(
        &mut self,
        q: &InboxQuery,
        senders: &[String],
        reader: Option<(&str, Option<&str>)>,
        unanswered: bool,
        clock: impl FnOnce() -> u64,
    ) -> Result<(Inbox, Vec<String>), MailError> {
        let ttl = self.ttl;
        let pure = self.pure_reads;
        let tx = self.read_tx()?;
        let mut q = q.clone();
        // The lock may have waited past a role deadline. Bind time only once
        // the snapshot is acquired, never to the caller's earlier attempt.
        q.now_ms = clock();
        if let Some((actor, mailbox)) = reader {
            q.mailboxes = read_mailboxes_on(&tx, ttl, actor, mailbox, q.now_ms)?;
        }
        Self::purge_before_read(&tx, pure, q.now_ms)?;
        let after = q.after.unwrap_or(0);
        let level_only = q.level_unacked && !q.all;
        let mut matched: Vec<(u64, bool)> = Vec::new();
        {
            let mut stmt = tx.prepare(&inbox_select(q.unparked, q.level_unacked, q.all))?;
            let parse = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, String, bool, String)> {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            };
            let mut collect =
                |row: rusqlite::Result<(i64, String, bool, String)>| -> Result<(), MailError> {
                    let (seq, kind, in_room, sender) = row?;
                    let wanted = |kinds: &[String]| kinds.is_empty() || kinds.contains(&kind);
                    let kind_wanted = if q.kinds.is_empty() {
                        kind != "receipt"
                    } else {
                        q.kinds.contains(&kind)
                    };
                    let from = senders.is_empty() || senders.contains(&sender);
                    if from && kind_wanted && (!in_room || wanted(&q.room_kinds)) {
                        let urgent = matches!(kind.as_str(), "handoff" | "question");
                        matched.push((ms(seq), urgent));
                    }
                    Ok(())
                };
            for mailbox in &q.mailboxes {
                if level_only {
                    let rows = stmt.query_map(
                        params![mailbox, q.room, unanswered, q.thread, q.reply_to, q.signal],
                        parse,
                    )?;
                    for row in rows {
                        collect(row)?;
                    }
                } else {
                    let rows = stmt.query_map(
                        params![
                            mailbox,
                            q.room,
                            unanswered,
                            q.thread,
                            q.reply_to,
                            q.signal,
                            sql_ms(after),
                            q.all
                        ],
                        parse,
                    )?;
                    for row in rows {
                        collect(row)?;
                    }
                }
            }
        }
        matched.sort_unstable_by_key(|&(seq, _)| seq);
        matched.dedup_by_key(|item| item.0);
        if q.prioritize_urgent {
            matched.sort_unstable_by_key(|&(seq, urgent)| (!urgent, seq));
        }
        let more = q.limit.is_some_and(|l| matched.len() > l);
        if let Some(limit) = q.limit {
            matched.truncate(limit);
        }
        let seqs: Vec<u64> = matched.iter().map(|&(seq, _)| seq).collect();
        // The listed messages in one read, and their acked sets in one
        // more ([`hydrate`]), however many there are.
        let mut messages = if seqs.is_empty() {
            Vec::new()
        } else {
            let order = if q.prioritize_urgent {
                "CASE WHEN m.kind IN ('handoff', 'question') THEN 0 ELSE 1 END, m.seq ASC"
            } else {
                "m.seq"
            };
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM msg_messages m LEFT JOIN msg_bodies b ON b.seq = m.seq
                 WHERE m.seq IN (SELECT value FROM json_each(?1)) ORDER BY {order}"
            );
            let listed = Value::from(seqs.clone()).to_string();
            heads(&mut tx.prepare(&sql)?.query(params![listed])?)?
        };
        hydrate(&tx, &mut messages)?;
        Self::mask_after_read(&tx, pure, &mut messages, q.now_ms)?;
        let event_cursor = crate::events::head_in(&tx)?.encode();
        tx.commit()?;
        let max_seq = seqs.iter().copied().max().unwrap_or(after);
        let cursor = if q.level_unacked {
            max_seq.max(after)
        } else {
            max_seq
        };
        Ok((
            Inbox {
                messages,
                event_cursor,
                cursor,
                more,
            },
            q.mailboxes,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::{Outgoing, Retention, To};
    use crate::store::Upgrade;
    use serde_json::json;

    fn open_scratch() -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("mdkg-inbox-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let store = Store::open_with(&path, 60_000, Upgrade::Allow).unwrap();
        (dir, store)
    }

    fn send(store: &mut Store, id: &str, kind: &str, to: &str, now_ms: u64) -> u64 {
        store
            .send(&Outgoing {
                message_id: id.into(),
                context_id: None,
                kind: kind.into(),
                sender: "a".into(),
                via: None,
                sender_mailboxes: vec![],
                to: To::Mailboxes(vec![to.into()]),
                reference_ids: vec![],
                parts: json!([{"kind": "text", "text": id}]),
                retention: Retention::Durable,
                human_hold_days: 7,
                now_ms,
            })
            .unwrap()
            .0
            .seq
    }

    #[test]
    fn level_unacked_surfaces_older_unacked_sorts_urgent_first_and_floors_cursor() {
        let (dir, mut store) = open_scratch();
        let s1 = send(&mut store, "n1", "note", "b", 10);
        let s2 = send(&mut store, "h2", "handoff", "b", 20);
        let s3 = send(&mut store, "q3", "question", "b", 30);
        let s4 = send(&mut store, "no4", "notice", "b", 40);
        assert_eq!((s1, s2, s3, s4), (1, 2, 3, 4));

        // N1: full page is urgent-first: [handoff #2, question #3, note #1, notice #4].
        let q = InboxQuery {
            mailboxes: vec!["b".into()],
            level_unacked: true,
            prioritize_urgent: true,
            now_ms: 50,
            ..InboxQuery::default()
        };
        let (page, _) = store
            .inbox_from_resolved(&q, &[], None, false, || 50)
            .unwrap();
        let got: Vec<&str> = page
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(got, vec!["h2", "q3", "n1", "no4"]);
        assert_eq!(page.cursor, 4);
        assert!(!page.more);

        // N2: limit=1 + ack progression keeps cursor monotonic: 2 -> 3 -> 3 -> 4.
        let step = |store: &mut Store, after: Option<u64>| {
            let q = InboxQuery {
                mailboxes: vec!["b".into()],
                after,
                limit: Some(1),
                level_unacked: true,
                prioritize_urgent: true,
                now_ms: 60,
                ..InboxQuery::default()
            };
            store
                .inbox_from_resolved(&q, &[], None, false, || 60)
                .unwrap()
                .0
        };
        let mark_and_ack = |store: &mut Store, msg: &crate::mail::Message, now: u64| {
            store
                .mark_shown(&[crate::mail::Shown::of(msg)], &["b".into()], now)
                .unwrap();
            store
                .ack(
                    std::slice::from_ref(&msg.message_id),
                    &["b".into()],
                    "b",
                    None,
                    None,
                    now + 1,
                )
                .unwrap();
        };
        let p1 = step(&mut store, None);
        assert_eq!(p1.messages[0].message_id, "h2");
        assert_eq!((p1.cursor, p1.more), (2, true));
        mark_and_ack(&mut store, &p1.messages[0], 61);

        let p2 = step(&mut store, Some(p1.cursor));
        assert_eq!(p2.messages[0].message_id, "q3");
        assert_eq!((p2.cursor, p2.more), (3, true));
        mark_and_ack(&mut store, &p2.messages[0], 63);

        let p3 = step(&mut store, Some(p2.cursor));
        assert_eq!(p3.messages[0].message_id, "n1");
        assert_eq!((p3.cursor, p3.more), (3, true));
        mark_and_ack(&mut store, &p3.messages[0], 65);

        let p4 = step(&mut store, Some(p3.cursor));
        assert_eq!(p4.messages[0].message_id, "no4");
        assert_eq!((p4.cursor, p4.more), (4, false));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn edge_triggered_mixed_watch_keeps_page_cursor_without_floor() {
        let (dir, mut store) = open_scratch();
        send(&mut store, "m1", "note", "b", 10);
        send(&mut store, "m2", "handoff", "b", 20);
        send(&mut store, "m3", "note", "b", 30);

        // Edge-triggered query (level_unacked=false, prioritize_urgent=false)
        // with resolved prefix 0 and limit=1 returns #1 with cursor=1,
        // preserving seq ASC order and never jumping cursor forward.
        let q = InboxQuery {
            mailboxes: vec!["b".into()],
            after: Some(0),
            limit: Some(1),
            level_unacked: false,
            prioritize_urgent: false,
            now_ms: 40,
            ..InboxQuery::default()
        };
        let (page, _) = store
            .inbox_from_resolved(&q, &[], None, false, || 40)
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].seq, 1);
        assert_eq!(page.cursor, 1);
        assert!(page.more);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn level_unacked_query_uses_mailbox_state_index() {
        let (dir, store) = open_scratch();
        let sql = format!("EXPLAIN QUERY PLAN {}", inbox_select(true, true, false));
        let mut stmt = store.conn.prepare(&sql).unwrap();
        let plan: Vec<String> = stmt
            .query_map(
                params![
                    "b",
                    Option::<String>::None,
                    false,
                    Option::<String>::None,
                    Option::<String>::None,
                    Option::<String>::None
                ],
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("msg_deliveries_mailbox")),
            "expected msg_deliveries_mailbox index seek, got: {plan:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
