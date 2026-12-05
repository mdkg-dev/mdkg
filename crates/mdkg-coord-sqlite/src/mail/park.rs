//! A watch's failed handling attempts and parked deliveries (TWOM-U1K),
//! and the acks and failure reports bound to the attempt that delivered
//! their message ([`crate::watch_cursor`]).

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::Value;

use super::{
    Acked, MailError, Outgoing, Retention, Skipped, To, ack_in, body_digest, check_role_mailbox_on,
    message_by_id, ms, not_cancelled, purge_due, request_digest, send_in, sql_ms,
};
use crate::Store;
use crate::ledger::{ExpiryPolicy, SendFlow};

/// Failed handling attempts and parked deliveries (TWOM-U1K), created by
/// every writing open (`finish_open`), store schema "8".
/// A failure is counted once per mailbox, message and attempt; a parked
/// delivery is left out of every wait ([`InboxQuery::unparked`]) and
/// names the one notice its parking sent.
pub(crate) const PARK_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS msg_failures (
    mailbox TEXT NOT NULL,
    seq INTEGER NOT NULL,
    attempt TEXT NOT NULL,
    failed_by TEXT NOT NULL,
    failed_ms INTEGER NOT NULL,
    outcome TEXT,
    PRIMARY KEY (mailbox, seq, attempt)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS msg_parked (
    mailbox TEXT NOT NULL,
    seq INTEGER NOT NULL,
    failures INTEGER NOT NULL,
    notice TEXT NOT NULL,
    parked_ms INTEGER NOT NULL,
    PRIMARY KEY (mailbox, seq)
) WITHOUT ROWID;
";

/// The sender of a parked delivery's notice.
pub const PARK_SENDER: &str = "mdkg:mail";

/// The data part schema of a parked delivery's notice.
pub const PARK_SCHEMA_ID: &str = "mdkg.mail.parked.v1";

/// The attempt an ack or a failure report names, in its one canonical
/// spelling ([`crate::watch_cursor::attempt_token`]): only the attempt that
/// delivered a message counts for it.
#[derive(Debug, Clone, Copy)]
pub struct Fence<'a> {
    pub attempt: &'a str,
}

/// A failure [`Store::fail_delivery`] recorded, for one delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    pub message_id: String,
    pub mailbox: String,
    /// Distinct failed attempts counted for the delivery so far.
    pub failures: u64,
    /// Whether the delivery is parked (by this report or an earlier one).
    pub parked: bool,
    /// The notice its parking sent, once parked.
    pub notice: Option<String>,
    /// Set when the delivery was retired before this report, so nothing
    /// was counted: `superseded`, its sender replaced the message
    /// (`--supersedes` or `--slot`) and mdkg acked it then (TWOM-U2-F1).
    pub skipped: Option<Skipped>,
}

/// One delivery as an ack or failure report finds it: its mailbox, its
/// state, when it was first shown there, and whether its sender
/// superseded it.
pub(super) type Held = (String, String, Option<i64>, bool);

/// The deliveries of message `seq` to the mailboxes `listed` names (a JSON
/// array), in mailbox order. A sender's supersession is mdkg's ack `via`
/// `supersede` (`ledger::on_send`), never a recipient's: [`ack_in`]
/// refuses an actor's ack that would write it.
pub(super) fn deliveries_to(
    tx: &Transaction<'_>,
    seq: i64,
    listed: &str,
) -> Result<Vec<Held>, MailError> {
    let mut held = tx.prepare_cached(
        "SELECT mailbox, state, shown_ms,
             state = 'acked' AND acked_by IS 'mdkg' AND acked_via IS 'supersede'
         FROM msg_deliveries
         WHERE seq = ?1 AND mailbox IN (SELECT value FROM json_each(?2)) ORDER BY mailbox",
    )?;
    let rows = held.query_map(params![seq, listed], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// `mailboxes` as the JSON array [`deliveries_to`] takes.
pub(super) fn listed(mailboxes: &[String]) -> String {
    Value::from(mailboxes.to_vec()).to_string()
}

/// Refuses ([`MailError::Fenced`]) unless `fence`'s attempt delivered
/// message `seq` to every one of `mailboxes`: a displaced arm's delivery
/// was never recorded, and another message's attempt doesn't count.
fn fenced_in(
    tx: &Transaction<'_>,
    seq: i64,
    mailboxes: &[String],
    fence: &Fence<'_>,
) -> Result<(), MailError> {
    for mailbox in mailboxes {
        if !crate::watch_cursor::delivered_in(tx, mailbox, ms(seq), fence.attempt)? {
            return Err(MailError::Fenced);
        }
    }
    Ok(())
}

/// Parks the delivery of message `id` (number `seq`) to `mailbox` after
/// `failures` failed attempts, in the caller's transaction, and sends its
/// one notice to `root`, the reporting actor's own mailbox (a role's
/// parked delivery is reported to the actor holding the role, not back to
/// the role): from [`PARK_SENDER`], kind `notice`, with a data part
/// ([`PARK_SCHEMA_ID`]) naming the mailbox, the message and the count. The
/// notice's id, also its conversation, is `mdkg.park.<seq>.<k>`, the first
/// `k` from the message's parked deliveries before it that no message or
/// conversation already uses. Returns that id.
fn park_in(
    tx: &Transaction<'_>,
    id: &str,
    seq: i64,
    mailbox: &str,
    root: &str,
    failures: u64,
    now_ms: u64,
) -> Result<String, MailError> {
    let before: i64 = tx.query_row(
        "SELECT COUNT(*) FROM msg_parked WHERE seq = ?1",
        params![seq],
        |r| r.get(0),
    )?;
    let mut k = ms(before);
    let notice = loop {
        let candidate = format!("mdkg.park.{seq}.{k}");
        let used = message_by_id(tx, &candidate)?.is_some()
            || tx
                .prepare_cached("SELECT 1 FROM msg_messages WHERE context_id = ?1")?
                .exists(params![candidate])?;
        if !used {
            break candidate;
        }
        k += 1;
    };
    let parts = serde_json::json!([{
        "kind": "data",
        "mediaType": "application/json",
        "data": {
            "schema": PARK_SCHEMA_ID,
            "mailbox": mailbox,
            "message_id": id,
            "failures": failures,
        },
    }]);
    let out = Outgoing {
        message_id: notice.clone(),
        context_id: None,
        kind: "notice".into(),
        sender: PARK_SENDER.into(),
        via: None,
        sender_mailboxes: Vec::new(),
        to: To::Mailboxes(vec![root.to_owned()]),
        reference_ids: Vec::new(),
        parts,
        retention: Retention::Durable,
        human_hold_days: 0,
        now_ms,
    };
    let (text, digest, size) = body_digest(&out.parts)?;
    let request = request_digest(&out, &digest)?;
    send_in(
        tx,
        &out,
        None,
        &request,
        &text,
        &digest,
        size,
        &SendFlow::default(),
        &ExpiryPolicy::default(),
        0,
    )?;
    tx.prepare_cached(
        "INSERT INTO msg_parked (mailbox, seq, failures, notice, parked_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        mailbox,
        seq,
        sql_ms(failures),
        notice,
        sql_ms(now_ms)
    ])?;
    Ok(notice)
}

impl Store {
    /// [`Store::ack`] of one message a watch delivered, fenced: in the same
    /// transaction, refused with nothing acked ([`MailError::Fenced`])
    /// unless `fence`'s attempt delivered the message to every mailbox of
    /// `mailboxes` it was delivered to.
    #[allow(clippy::too_many_arguments)]
    pub fn ack_fenced(
        &mut self,
        id: &str,
        mailboxes: &[String],
        actor: &str,
        via: Option<&str>,
        outcome: Option<&str>,
        fence: &Fence<'_>,
        now_ms: u64,
    ) -> Result<Acked, MailError> {
        let grace = self.ack_grace_ms;
        let clock = self.role_clock;
        let cancel = self.cancel.clone();
        let tx = self.mail_tx()?;
        check_role_mailbox_on(&tx, actor, mailboxes, now_ms.max(clock()))?;
        let seq: Option<i64> = tx
            .query_row(
                "SELECT seq FROM msg_messages WHERE message_id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let seq = seq.ok_or_else(|| MailError::UnknownMessage(id.to_owned()))?;
        let reached: Vec<String> = deliveries_to(&tx, seq, &listed(mailboxes))?
            .into_iter()
            .map(|(mailbox, ..)| mailbox)
            .collect();
        if reached.is_empty() {
            return Err(MailError::NotHolder(id.to_owned()));
        }
        fenced_in(&tx, seq, &reached, fence)?;
        purge_due(&tx, now_ms)?;
        let result = ack_in(
            &tx,
            &[id.to_owned()],
            &reached,
            actor,
            via,
            outcome,
            now_ms,
            grace,
        )?;
        not_cancelled(cancel.as_deref())?;
        tx.commit()?;
        Ok(result)
    }

    /// Records that `actor` failed to handle message `id`, delivered to
    /// any of `mailboxes`, in the attempt `fence` names: counted once per
    /// mailbox, message and attempt, durably, and fenced as
    /// [`Store::ack_fenced`] is. The report that brings a delivery's count
    /// to `park_after` parks it (left out of every later wait) and sends
    /// one notice, from [`PARK_SENDER`] to `actor`'s own mailbox, in the same
    /// transaction: a repeated report, a later attempt or a race with
    /// another report never parks it twice or sends a second notice. An
    /// acked delivery isn't counted; one its sender superseded comes back
    /// with [`Failed::skipped`] set (TWOM-U2-F1). The rules for whose mail
    /// it is, and that it was shown, are [`Store::ack`]'s.
    #[allow(clippy::too_many_arguments)]
    pub fn fail_delivery(
        &mut self,
        id: &str,
        mailboxes: &[String],
        actor: &str,
        outcome: Option<&str>,
        fence: &Fence<'_>,
        park_after: u64,
        now_ms: u64,
    ) -> Result<Vec<Failed>, MailError> {
        let clock = self.role_clock;
        let cancel = self.cancel.clone();
        let tx = self.mail_tx()?;
        check_role_mailbox_on(&tx, actor, mailboxes, now_ms.max(clock()))?;
        let (seq, kind): (i64, String) = tx
            .query_row(
                "SELECT seq, kind FROM msg_messages WHERE message_id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| MailError::UnknownMessage(id.to_owned()))?;
        let mine = deliveries_to(&tx, seq, &listed(mailboxes))?;
        if mine.is_empty() {
            return Err(MailError::NotHolder(id.to_owned()));
        }
        if mine
            .iter()
            .any(|(_, state, shown, _)| state != "acked" && shown.is_none())
        {
            return Err(MailError::NotShown(id.to_owned()));
        }
        let reached: Vec<String> = mine.iter().map(|(m, ..)| m.clone()).collect();
        fenced_in(&tx, seq, &reached, fence)?;
        let mut failed = Vec::new();
        let mut newly = Vec::new();
        for (mailbox, state, _, superseded) in mine {
            let skipped = superseded.then(|| Skipped {
                message_id: id.to_owned(),
                seq: ms(seq),
                mailbox: mailbox.clone(),
                kind: kind.clone(),
                reason: "superseded",
            });
            let counted = state != "acked"
                && tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO msg_failures
                             (mailbox, seq, attempt, failed_by, failed_ms, outcome)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?
                    .execute(params![
                        mailbox,
                        seq,
                        fence.attempt,
                        actor,
                        sql_ms(now_ms),
                        outcome
                    ])?
                    > 0;
            let failures: i64 = tx.query_row(
                "SELECT COUNT(*) FROM msg_failures WHERE mailbox = ?1 AND seq = ?2",
                params![mailbox, seq],
                |r| r.get(0),
            )?;
            let failures = ms(failures);
            let mut notice: Option<String> = tx
                .query_row(
                    "SELECT notice FROM msg_parked WHERE mailbox = ?1 AND seq = ?2",
                    params![mailbox, seq],
                    |r| r.get(0),
                )
                .optional()?;
            if notice.is_none() && state != "acked" && failures >= park_after.max(1) {
                notice = Some(park_in(&tx, id, seq, &mailbox, actor, failures, now_ms)?);
            }
            if counted {
                newly.push(serde_json::json!({
                    "message_id": id,
                    "mailbox": mailbox,
                    "attempt": fence.attempt,
                    "failures": failures,
                    "parked": notice,
                }));
            }
            failed.push(Failed {
                message_id: id.to_owned(),
                mailbox,
                failures,
                parked: notice.is_some(),
                notice,
                skipped,
            });
        }
        if !newly.is_empty() {
            crate::log::append_mail(
                &tx,
                actor,
                "msg.fail",
                vec![format!("msg:{id}")],
                serde_json::json!({
                    "failed": newly,
                    "by": actor,
                    "outcome_digest": outcome.map(crate::log::text_digest),
                }),
            )?;
        }
        not_cancelled(cancel.as_deref())?;
        tx.commit()?;
        Ok(failed)
    }
}
