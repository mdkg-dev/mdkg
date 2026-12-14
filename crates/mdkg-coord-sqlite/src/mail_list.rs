//! `msg list`: mail across mailboxes, by kind, read-only. It opens the store
//! file read-only, as the decision audit does, and reads in one snapshot: no
//! ack, no shown mark, no purge, no log record. A body whose retention is up
//! but that no command has deleted yet reads as purged (`mail::DUE`, the
//! condition the purge deletes by), so a list answers the same whether or not
//! a purge ran first. [`read_backlog`] counts mailboxes' unacked mail the
//! same way, with no message in it.

use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::{Connection, params, params_from_iter, types::Value as Sql};

use crate::mail::{
    DUE, MESSAGE_COLUMNS, MailError, Message, ROLE_MAILBOX, ROLE_MAILBOX_ROLE, hydrate,
    message_head as head,
};
use crate::store::Store;

/// Selects the mailboxes `actor` may read given its live `own` mailboxes.
pub fn select_read_mailboxes(
    own: Vec<String>,
    actor: &str,
    selected: Option<&str>,
) -> Result<Vec<String>, MailError> {
    let is_person = mdkg_format::actor::is_person;
    match selected {
        None => Ok(own),
        Some(m) if is_person(m) || own.iter().any(|o| o == m) => Ok(vec![m.to_string()]),
        Some(m) if m == ROLE_MAILBOX && own.iter().any(|o| o == ROLE_MAILBOX_ROLE) => {
            Ok(vec![m.to_string()])
        }
        Some(m) if is_person(actor) && m.starts_with("graph:") => Ok(vec![m.to_string()]),
        Some(m) => Err(MailError::MailboxNotHeld {
            role: m.starts_with("role:"),
        }),
    }
}

/// The most messages one page holds, and the default.
pub const LIST_MAX: usize = 200;
pub const LIST_DEFAULT: usize = 50;
/// A page stops before the body that would take it past this many bytes
/// (as stored); its first message is always returned.
pub const LIST_MAX_BYTES: u64 = 1024 * 1024;

/// Which deliveries' state a message is listed by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListState {
    /// A delivery in scope is still unacked.
    #[default]
    Unacked,
    /// Every delivery in scope is acked (or there is none).
    Acked,
    Any,
}

impl ListState {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unacked" => Some(Self::Unacked),
            "acked" => Some(Self::Acked),
            "any" => Some(Self::Any),
            _ => None,
        }
    }
}

/// What [`read_list`] selects.
#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    /// Only these kinds (any of them); empty, every kind but `receipt`,
    /// including kinds this build doesn't know (as [`crate::mail::InboxQuery`]).
    pub kinds: Vec<String>,
    /// Mail delivered to these channels' current members, and posts to
    /// them.
    pub channels: Vec<String>,
    /// Mail delivered to these mailboxes.
    pub to: Vec<String>,
    /// Only mail from these senders; empty, every sender.
    pub senders: Vec<String>,
    pub state: ListState,
    /// Only this message (by id), for a role reader's `--body`.
    pub message: Option<String>,
    /// Only this graph's own mail: deliveries held for another graph
    /// (`graph:<id>/<actor>`) are neither matched nor returned. A role
    /// reader's read ([`read_list_as_holder`]) sets it.
    pub local_only: bool,
    /// Only messages after this sequence number.
    pub after: u64,
    /// Only messages before this sequence number (`None`: no bound): the
    /// next page of a newest-first list.
    pub before: Option<u64>,
    /// Newest first: one's own sent mail, read from the newest down (its
    /// next page names the returned cursor as `before`).
    pub newest_first: bool,
    /// 1 to [`LIST_MAX`].
    pub limit: usize,
    pub now_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    /// Oldest first, or newest first as [`ListQuery::newest_first`] asks;
    /// a due body is `None`, as a purged one.
    pub messages: Vec<Message>,
    /// The last sequence returned (the highest, or newest first the
    /// lowest), or when none `after` (newest first, `before` or 0).
    pub cursor: u64,
    /// More matched than this page holds.
    pub more: bool,
    /// The event-stream head from the same snapshot; `None` with no store.
    pub event_cursor: Option<String>,
    /// The mailboxes the scope resolved to (empty: every mailbox).
    pub mailboxes: Vec<String>,
}

/// Lists mail across mailboxes from the store at `path`, without writing
/// anything there. A missing store has no mail (and no channels).
pub fn read_list(path: &Path, q: &ListQuery) -> Result<Listing, MailError> {
    read_list_checked(path, q, None::<(&str, &str, fn() -> u64)>)
}

/// [`read_list`] for the holder of `role` (`role:orchestrator`, the role
/// reader of the role-reads design, 2026-11-12): refused with
/// [`MailError::MailboxNotHeld`] unless `actor` holds a live `role` lease
/// in the listing's own snapshot. Still read-only: no write, no lock, so a
/// worker's unread count and doorbell are unchanged. The caller sets
/// [`ListQuery::local_only`].
///
/// The lease is checked at the later of `q.now_ms` and `clock()`, read
/// once the listing's snapshot has begun, so a read that waited past the
/// deadline is refused.
pub fn read_list_as_holder(
    path: &Path,
    q: &ListQuery,
    actor: &str,
    role: &str,
    clock: impl Fn() -> u64,
) -> Result<Listing, MailError> {
    read_list_checked(path, q, Some((actor, role, clock)))
}

fn read_list_checked(
    path: &Path,
    q: &ListQuery,
    holder: Option<(&str, &str, impl Fn() -> u64)>,
) -> Result<Listing, MailError> {
    // One snapshot for the scope, the rows and the head. A read-only
    // connection can't write, whatever runs on it. An idle WAL store is
    // read on a locked immutable connection, so the read creates no
    // `-wal` or `-shm` (B3); the read may run again on contention.
    let listed = |conn: &Connection| -> Result<Listing, MailError> {
        let tx = conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        if let Some((actor, role, clock)) = &holder
            && !crate::mail::holds_role_on(&tx, actor, role, q.now_ms.max(clock()))?
        {
            return Err(MailError::MailboxNotHeld { role: true });
        }
        let listing = list_on(&tx, q)?;
        tx.finish()?;
        Ok(listing)
    };
    // The listing's own outcome is the probe's value, so a retry drops a
    // discarded attempt's error with the attempt.
    let read = Store::with_raw_read_only(path, |conn| Ok(listed(conn)))?.transpose()?;
    let Some(listing) = read else {
        // No store, no lease: nobody holds the role.
        if holder.is_some() {
            return Err(MailError::MailboxNotHeld { role: true });
        }
        if let Some(channel) = q.channels.first() {
            return Err(MailError::UnknownRoom(channel.clone()));
        }
        return Ok(Listing {
            messages: Vec::new(),
            cursor: empty_cursor(q),
            more: false,
            event_cursor: None,
            mailboxes: q.to.clone(),
        });
    };
    Ok(listing)
}

/// A page's cursor when it holds no message: where the next read starts.
fn empty_cursor(q: &ListQuery) -> u64 {
    if q.newest_first {
        q.before.unwrap_or(0)
    } else {
        q.after
    }
}

fn list_on(conn: &Connection, q: &ListQuery) -> Result<Listing, MailError> {
    let mut mailboxes: BTreeSet<String> = q.to.iter().cloned().collect();
    for channel in &q.channels {
        if !room_exists(conn, channel)? {
            return Err(MailError::UnknownRoom(channel.clone()));
        }
        mailboxes.extend(members_of(conn, channel)?);
    }
    let scoped = !q.channels.is_empty() || !q.to.is_empty();
    let limit = q.limit.clamp(1, LIST_MAX);

    // ?1 is the time now (DUE's), ?2 `after`; the rest follow in order.
    let mut args: Vec<Sql> = vec![
        Sql::Integer(sql_ms(q.now_ms)),
        Sql::Integer(sql_ms(q.after)),
    ];
    let mut sql = String::from("SELECT m.seq FROM msg_messages m WHERE m.seq > ?2");
    if let Some(before) = q.before {
        args.push(Sql::Integer(sql_ms(before)));
        sql.push_str(&format!(" AND m.seq < ?{}", args.len()));
    }
    if let Some(id) = &q.message {
        args.push(Sql::Text(id.clone()));
        sql.push_str(&format!(" AND m.message_id = ?{}", args.len()));
    }
    if q.kinds.is_empty() {
        sql.push_str(" AND m.kind != 'receipt'");
    } else {
        sql.push_str(" AND m.kind IN ");
        push_list(&mut sql, &mut args, &q.kinds);
    }
    if !q.senders.is_empty() {
        sql.push_str(" AND m.sender IN ");
        push_list(&mut sql, &mut args, &q.senders);
    }
    let mailboxes: Vec<String> = mailboxes.into_iter().collect();
    // Deliveries in scope: to a scope mailbox, or every delivery unscoped.
    let mut in_scope = String::new();
    if q.local_only {
        in_scope.push_str(" AND d.mailbox NOT LIKE 'graph:%'");
    }
    if scoped {
        in_scope.push_str(" AND d.mailbox IN ");
        push_list(&mut in_scope, &mut args, &mailboxes);
        sql.push_str(" AND (EXISTS (SELECT 1 FROM msg_deliveries d WHERE d.seq = m.seq");
        sql.push_str(&in_scope);
        sql.push(')');
        if !q.channels.is_empty() {
            sql.push_str(" OR m.room IN ");
            push_list(&mut sql, &mut args, &q.channels);
        }
        sql.push(')');
    } else if q.local_only {
        // Unscoped, but only mail delivered to a mailbox of this graph.
        sql.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM msg_deliveries d WHERE d.seq = m.seq{in_scope})"
        ));
    }
    let open = format!(
        "EXISTS (SELECT 1 FROM msg_deliveries d WHERE d.seq = m.seq AND d.state != 'acked'{in_scope})"
    );
    match q.state {
        ListState::Unacked => sql.push_str(&format!(" AND {open}")),
        ListState::Acked => sql.push_str(&format!(" AND NOT {open}")),
        ListState::Any => {}
    }
    args.push(Sql::Integer(i64::try_from(limit + 1).unwrap_or(i64::MAX)));
    let order = if q.newest_first { "DESC" } else { "ASC" };
    sql.push_str(&format!(" ORDER BY m.seq {order} LIMIT ?{}", args.len()));
    // ?1 is DUE's, read in the page's projection below.

    // The page's messages in this one read, each with whether its body is
    // due ([`DUE`], at ?1), stopping at the byte budget; their acked sets
    // in one more ([`hydrate`]). No statement per message.
    let due = DUE.as_str();
    let columns = format!(
        "SELECT {MESSAGE_COLUMNS}, ({due}) FROM msg_messages m LEFT JOIN msg_bodies b ON b.seq = m.seq"
    );
    let mut stmt = conn.prepare(&sql.replacen("SELECT m.seq FROM msg_messages m", &columns, 1))?;
    let mut rows = stmt.query(params_from_iter(args.iter()))?;
    let mut messages = Vec::new();
    let mut more = false;
    let mut bytes = 0u64;
    while let Some(row) = rows.next()? {
        if messages.len() == limit {
            more = true;
            break;
        }
        let mut message = head(row)?;
        // The column after [`MESSAGE_COLUMNS`]'s 13.
        if row.get::<_, Option<bool>>(13)?.unwrap_or(false) {
            message.parts = None;
        }
        if message.parts.is_some() {
            if !messages.is_empty() && bytes.saturating_add(message.size) > LIST_MAX_BYTES {
                more = true;
                break;
            }
            bytes = bytes.saturating_add(message.size);
        }
        messages.push(message);
    }
    drop(rows);
    hydrate(conn, &mut messages)?;
    if q.local_only {
        for message in &mut messages {
            message
                .deliveries
                .retain(|d| !d.mailbox.starts_with("graph:"));
        }
    }
    let event_cursor = crate::events::head_in(conn)?.encode();
    let cursor = messages.last().map_or_else(|| empty_cursor(q), |m| m.seq);
    Ok(Listing {
        messages,
        cursor,
        more,
        event_cursor: Some(event_cursor),
        mailboxes,
    })
}

/// One kind of a mailbox's unacked mail: how many, and when the oldest was
/// sent. No body, sender, subject or id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindBacklog {
    pub kind: String,
    pub unacked: u64,
    /// The oldest unacked message's send time (ms since the epoch).
    pub oldest_sent_ms: u64,
}

/// One kind (`question` or `decision`) of a mailbox's unanswered mail: how
/// many, and when the oldest was sent. No body, sender, subject or id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindUnanswered {
    pub kind: String,
    pub unanswered: u64,
    /// The oldest unanswered message's send time (ms since the epoch).
    pub oldest_sent_ms: u64,
}

/// A mailbox's unacked mail by kind, and its unanswered questions and
/// decisions by kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxStats {
    pub mailbox: String,
    pub backlog: Vec<KindBacklog>,
    pub unanswered: Vec<KindUnanswered>,
}

/// Each mailbox's unacked mail by kind, from the store at `path`, without
/// writing anything there (as [`read_list`]: no ack, no shown mark, no
/// purge, no log record), in one snapshot. Receipts aren't counted, as a
/// plain inbox hides them; every other kind is, unknown ones included. A
/// mailbox with no unacked mail, or a missing store, has no rows. The
/// result keeps `mailboxes`' order, and each mailbox's kinds are sorted.
pub fn read_backlog(
    path: &Path,
    mailboxes: &[String],
) -> Result<Vec<(String, Vec<KindBacklog>)>, MailError> {
    Ok(read_counts(path, mailboxes, false)?
        .into_iter()
        .map(|s| (s.mailbox, s.backlog))
        .collect())
}

/// [`read_backlog`], and with it each mailbox's unanswered questions and
/// decisions, in the same snapshot and with the same guarantees. A
/// question or decision delivered there is unanswered, acked or not, until
/// a later message that references it is sent by one of its recipients or
/// their importing writer: the rule `msg pending` uses.
pub fn read_stats(path: &Path, mailboxes: &[String]) -> Result<Vec<MailboxStats>, MailError> {
    read_counts(path, mailboxes, true)
}

fn read_counts(
    path: &Path,
    mailboxes: &[String],
    unanswered: bool,
) -> Result<Vec<MailboxStats>, MailError> {
    let empty = || {
        mailboxes
            .iter()
            .map(|m| MailboxStats {
                mailbox: m.clone(),
                backlog: Vec::new(),
                unanswered: Vec::new(),
            })
            .collect()
    };
    Store::with_raw_read_only(path, |conn| Ok(counts_on(conn, empty(), unanswered)))?
        .unwrap_or_else(|| Ok(empty()))
}

fn counts_on(
    conn: &Connection,
    mut out: Vec<MailboxStats>,
    unanswered: bool,
) -> Result<Vec<MailboxStats>, MailError> {
    let tx = conn.unchecked_transaction()?;
    crate::store::check_mail_schema(&tx)?;
    {
        let mut stmt = tx.prepare(
            "SELECT m.kind, COUNT(*), MIN(m.sent_ms) FROM msg_deliveries d
             JOIN msg_messages m ON m.seq = d.seq
             WHERE d.mailbox = ?1 AND d.state = 'delivered' AND m.kind != 'receipt'
             GROUP BY m.kind ORDER BY m.kind",
        )?;
        for stats in &mut out {
            let rows = stmt.query_map(params![stats.mailbox], |r| {
                Ok(KindBacklog {
                    kind: r.get(0)?,
                    unacked: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    oldest_sent_ms: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                })
            })?;
            stats.backlog = rows.collect::<Result<_, _>>()?;
        }
    }
    if unanswered {
        let mut stmt = tx.prepare(&format!(
            "SELECT m.kind, COUNT(*), MIN(m.sent_ms) FROM msg_deliveries d
             JOIN msg_messages m ON m.seq = d.seq
             WHERE d.mailbox = ?1 AND m.kind IN ('question', 'decision')
               AND m.message_id NOT IN (SELECT message_id FROM ({}))
             GROUP BY m.kind ORDER BY m.kind",
            crate::mail::ANSWER_REFS_SQL
        ))?;
        for stats in &mut out {
            let rows = stmt.query_map(params![stats.mailbox], |r| {
                Ok(KindUnanswered {
                    kind: r.get(0)?,
                    unanswered: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    oldest_sent_ms: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                })
            })?;
            stats.unanswered = rows.collect::<Result<_, _>>()?;
        }
    }
    tx.finish()?;
    Ok(out)
}

/// Appends `(?a, ?b, ...)` binding `items`, or `(NULL)`, which matches
/// nothing, when there are none.
fn push_list(sql: &mut String, args: &mut Vec<Sql>, items: &[String]) {
    if items.is_empty() {
        sql.push_str("(NULL)");
        return;
    }
    sql.push('(');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        args.push(Sql::Text(item.clone()));
        sql.push_str(&format!("?{}", args.len()));
    }
    sql.push(')');
}

fn sql_ms(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn room_exists(conn: &Connection, room: &str) -> Result<bool, MailError> {
    Ok(conn
        .prepare("SELECT 1 FROM msg_rooms WHERE name = ?1")?
        .exists(params![room])?)
}

fn members_of(conn: &Connection, room: &str) -> Result<Vec<String>, MailError> {
    let mut stmt =
        conn.prepare("SELECT mailbox FROM msg_members WHERE room = ?1 ORDER BY mailbox")?;
    let rows = stmt.query_map(params![room], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}
