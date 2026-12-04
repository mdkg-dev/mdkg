//! Set-based "has the reviewer answered" (`msg answered`): any number of
//! (request, reviewer, after_seq) asks answered in one query, each by a
//! seek on the covering index `msg_messages_answered` (context_id, sender,
//! kind, seq), with no thread read and no process.
//!
//! A request names a message, whose conversation is used, or a
//! conversation (context) itself, as `msg thread` takes it. Message rows
//! are never deleted (a purge drops only bodies), so an answer, once
//! there, stays.

use rusqlite::params;

use super::{Inbox, InboxQuery, MailError, sql_ms};
use crate::Store;

/// One ask: did `reviewer` post one of the answer kinds in `request`'s
/// conversation after store-wide seq `after_seq`?
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// A message id (its context is used) or a context id.
    pub request: String,
    /// The answering mailbox, matched against a message's sender.
    pub reviewer: String,
    /// Only messages with a greater seq count.
    pub after_seq: u64,
}

/// One ask's answer, in the asks' order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answered {
    /// Whether the request names a message or a conversation the store
    /// holds; an unknown one is never answered.
    pub known: bool,
    /// The seq of the earliest answering message, if any.
    pub seq: Option<u64>,
}

/// The asks come in as one JSON array of `[request, reviewer, after_seq]`
/// and the answer kinds as another; each ask resolves its conversation
/// once (a message id by the unique `message_id` index, else the request
/// itself), then finds its earliest answer by a seek on
/// `msg_messages_answered`.
const ANSWERED_SQL: &str = "
WITH asks AS (
    SELECT CAST(a.key AS INTEGER) AS i,
           json_extract(a.value, '$[0]') AS request,
           json_extract(a.value, '$[1]') AS reviewer,
           json_extract(a.value, '$[2]') AS after_seq
    FROM json_each(?1) AS a
),
resolved AS (
    SELECT i, reviewer, after_seq,
           COALESCE(
               (SELECT r.context_id FROM msg_messages AS r WHERE r.message_id = asks.request),
               asks.request
           ) AS context
    FROM asks
)
SELECT i,
       EXISTS (SELECT 1 FROM msg_messages AS c WHERE c.context_id = resolved.context),
       (SELECT MIN(m.seq) FROM msg_messages AS m
        WHERE m.context_id = resolved.context
          AND m.sender = resolved.reviewer
          AND m.kind IN (SELECT k.value FROM json_each(?2) AS k)
          AND m.seq > resolved.after_seq)
FROM resolved
ORDER BY i";

impl Store {
    /// Questions and decisions delivered to the actor or its current roles,
    /// including acknowledged deliveries, with no stored reply reference.
    /// Reading does not mark mail shown or acknowledge it.
    pub fn pending_for_actor(
        &mut self,
        actor: &str,
        after: u64,
        limit: usize,
        clock: impl FnOnce() -> u64,
    ) -> Result<(Inbox, Vec<String>), MailError> {
        self.pending_for_actor_in(actor, None, after, limit, clock)
    }

    /// Like [`Store::pending_for_actor`], with a mailbox selection that is
    /// resolved in the read snapshot.
    pub fn pending_for_actor_in(
        &mut self,
        actor: &str,
        mailbox: Option<&str>,
        after: u64,
        limit: usize,
        clock: impl FnOnce() -> u64,
    ) -> Result<(Inbox, Vec<String>), MailError> {
        let query = InboxQuery {
            mailboxes: Vec::new(),
            kinds: vec!["question".into(), "decision".into()],
            room: None,
            room_kinds: Vec::new(),
            after: Some(after),
            limit: Some(limit),
            all: true,
            now_ms: 0,
            ..InboxQuery::default()
        };
        self.inbox_from_resolved(&query, &[], Some((actor, mailbox)), true, clock)
    }

    /// For each ask, in order, whether its request is known and the seq of
    /// its earliest answer: a message from the reviewer, of one of `kinds`,
    /// in the request's conversation, after its `after_seq`. One read
    /// transaction and one query, however many asks.
    pub fn answered(&mut self, asks: &[Ask], kinds: &[String]) -> Result<Vec<Answered>, MailError> {
        if asks.is_empty() {
            return Ok(Vec::new());
        }
        let asks_json = serde_json::Value::Array(
            asks.iter()
                .map(|a| serde_json::json!([a.request, a.reviewer, sql_ms(a.after_seq)]))
                .collect(),
        )
        .to_string();
        let kinds_json = serde_json::Value::from(kinds.to_vec()).to_string();
        let tx = self.read_tx()?;
        let answers = {
            let mut stmt = tx.prepare(ANSWERED_SQL)?;
            let rows = stmt.query_map(params![asks_json, kinds_json], |r| {
                Ok(Answered {
                    known: r.get(1)?,
                    seq: r.get::<_, Option<i64>>(2)?.map(|s| s.max(0) as u64),
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        tx.commit()?;
        Ok(answers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::{Outgoing, Retention, To};

    fn ask(request: &str, reviewer: &str, after_seq: u64) -> Ask {
        Ask {
            request: request.into(),
            reviewer: reviewer.into(),
            after_seq,
        }
    }

    fn findings() -> Vec<String> {
        vec!["findings".into()]
    }

    /// A store in a folder removed when the test ends.
    struct Fixture(std::path::PathBuf, Store);

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn fixture() -> Fixture {
        let dir = crate::mail::snapshot_temp::dir("mdkg-answered");
        let store =
            Store::open_with(&dir.join("coord.sqlite"), 1000, crate::Upgrade::Allow).unwrap();
        Fixture(dir, store)
    }

    fn send(store: &mut Store, id: &str, context: &str, kind: &str, sender: &str, to: &str) -> u64 {
        let out = Outgoing {
            message_id: id.into(),
            context_id: Some(context.into()),
            kind: kind.into(),
            sender: sender.into(),
            via: None,
            sender_mailboxes: vec![sender.into()],
            to: To::Mailboxes(vec![to.into()]),
            reference_ids: Vec::new(),
            parts: serde_json::json!([{"kind": "text", "text": "x"}]),
            retention: Retention::Durable,
            human_hold_days: 7,
            now_ms: 1,
        };
        store.send(&out).expect("sent").0.seq
    }

    #[test]
    fn answers_by_sender_kind_and_seq_in_the_requests_conversation() {
        let mut f = fixture();
        let store = &mut f.1;
        let request = send(store, "req-1", "ctx-1", "review_request", "worker", "rev");
        let early = send(store, "f-early", "ctx-1", "note", "rev", "worker");
        let found = send(store, "f-1", "ctx-1", "findings", "rev", "worker");
        let other = send(store, "f-other", "ctx-2", "findings", "rev", "worker");
        let answers = store
            .answered(
                &[
                    // By message id and by context.
                    ask("req-1", "rev", request),
                    ask("ctx-1", "rev", request),
                    // Answered only at or before after_seq.
                    ask("req-1", "rev", found),
                    // Another sender, another conversation, an unknown one.
                    ask("req-1", "other", 0),
                    ask("ctx-2", "rev", 0),
                    ask("nowhere", "rev", 0),
                ],
                &findings(),
            )
            .expect("answered");
        let seqs: Vec<_> = answers.iter().map(|a| a.seq).collect();
        assert_eq!(
            seqs,
            vec![Some(found), Some(found), None, None, Some(other), None]
        );
        let known: Vec<_> = answers.iter().map(|a| a.known).collect();
        assert_eq!(known, vec![true, true, true, true, true, false]);
        // Another kind counts only when asked for.
        let notes = store
            .answered(&[ask("req-1", "rev", request)], &["note".into()])
            .expect("answered");
        assert_eq!(notes[0].seq, Some(early));
        assert!(store.answered(&[], &findings()).expect("none").is_empty());
    }

    #[test]
    fn each_answer_is_a_seek_on_the_covering_index() {
        let f = fixture();
        // Opening the store made the index.
        let plan: Vec<String> = {
            let mut stmt =
                f.1.conn
                    .prepare(&format!("EXPLAIN QUERY PLAN {ANSWERED_SQL}"))
                    .expect("plan");
            stmt.query_map(params!["[]", "[]"], |r| r.get::<_, String>(3))
                .expect("rows")
                .collect::<Result<_, _>>()
                .expect("plan rows")
        };
        assert!(
            plan.iter()
                .any(|p| p.contains("USING COVERING INDEX msg_messages_answered")),
            "{plan:#?}"
        );
        // No full scan of the messages anywhere.
        assert!(
            !plan.iter().any(|p| p.starts_with("SCAN m")
                || p.starts_with("SCAN c")
                || p.starts_with("SCAN r")),
            "{plan:#?}"
        );
    }
}
