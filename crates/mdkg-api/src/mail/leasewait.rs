//! Lease requests left waiting: which ones are past the stale threshold,
//! and the one notice to each side once one is.
//!
//! Nothing here runs on a timer. A read command (`agents status`) only
//! reports the waiting requests, on a read-only store ([`report`]); they
//! are sent where a writer already runs, the holder's and the asker's turn
//! admission ([`check`]). Each notice has a message id and body
//! derived from the request alone, so sending it again is the store's
//! same-request no-op: "once" needs no state of its own.

use std::path::Path;

use mdkg_coord::Status;
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::mail::{Message, Outgoing, To};
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{human_hold_days, lease_request_context_of, mail_error, retention};
use crate::actor::check_mailbox;
use crate::credentials::looks_secret;
use crate::store::store_error;
use mdkg_format::time::rfc3339;

/// Where the threshold is set, as a JSON pointer into the effective config.
pub const STALE_AFTER_POINTER: &str = "/orchestration/lease_requests/stale_after_minutes";

/// The threshold when the config sets none.
pub const STALE_AFTER_DEFAULT_MINUTES: u64 = 15;

/// Who the kernel's notices name as their writer.
pub const NOTICE_VIA: &str = "mdkg";

/// How long a lease request waits before it is stale, in milliseconds,
/// from the effective config (any layer). A value that isn't a whole
/// number of minutes leaves the default.
pub fn stale_after_ms(config: &Value) -> u64 {
    config
        .pointer(STALE_AFTER_POINTER)
        .and_then(Value::as_u64)
        .unwrap_or(STALE_AFTER_DEFAULT_MINUTES)
        .saturating_mul(60_000)
}

/// One lease request still waiting on its holder. Every field comes from
/// the coordinator (the question's header and the lease's own record),
/// never from the message body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WaitingLeaseRequest {
    /// The request, to answer with `msg send --reply-to`.
    pub message_id: String,
    /// Who asked.
    pub requester: String,
    /// Who holds the lease asked about.
    pub holder: String,
    /// The lease asked about.
    pub lease: String,
    /// The lease's path or name.
    pub path: String,
    /// When it was asked (RFC 3339, UTC).
    pub sent_at: String,
    /// How long it has waited, in milliseconds.
    pub waiting_ms: u64,
    /// It has waited at least the threshold.
    pub stale: bool,
}

/// Every lease request still waiting: an unanswered question in its
/// asker's own conversation (`lease:<lease>:<asker>`) about a lease its
/// recipient still holds. One per asker and lease (the oldest), oldest
/// first.
pub fn waiting(
    store: &mut Store,
    now: u64,
    stale_after_ms: u64,
) -> Result<Vec<WaitingLeaseRequest>, GraphError> {
    let questions = store.unanswered_lease_questions().map_err(mail_error)?;
    let mut asked: Vec<(&Message, &str)> = Vec::new();
    for m in &questions {
        let Some(lease) = m
            .context_id
            .strip_prefix("lease:")
            .and_then(|rest| rest.split(':').next())
        else {
            continue;
        };
        // Only the asker's own conversation: another sender can't name
        // someone else's lease into this list.
        if lease_request_context_of(lease, &m.sender) != m.context_id {
            continue;
        }
        if !asked
            .iter()
            .any(|(q, l)| q.sender == m.sender && *l == lease)
        {
            asked.push((m, lease));
        }
    }
    if asked.is_empty() {
        return Ok(Vec::new());
    }
    let state = store.coordinator().map_err(store_error)?;
    Ok(asked
        .into_iter()
        .filter_map(|(m, lease)| {
            let held = state.leases().find(|l| {
                l.id.to_string() == lease
                    && l.confirmed
                    && l.status == Status::Active
                    && l.deadline > now
                    && m.deliveries.iter().any(|d| d.mailbox == l.owner)
            })?;
            let waiting_ms = now.saturating_sub(m.sent_ms);
            Some(WaitingLeaseRequest {
                message_id: m.message_id.clone(),
                requester: m.sender.clone(),
                holder: held.owner.clone(),
                lease: lease.to_string(),
                path: held.scope.to_string(),
                sent_at: rfc3339(m.sent_ms),
                waiting_ms,
                stale: waiting_ms >= stale_after_ms,
            })
        })
        .collect())
}

/// The id of the holder's re-notice for request `message_id`.
pub fn holder_notice_id(message_id: &str) -> String {
    format!("leasewait-holder-{message_id}")
}

/// The id of the notice to the asker's reports_to for `message_id`.
pub fn reports_to_notice_id(message_id: &str) -> String {
    format!("leasewait-reports-{message_id}")
}

/// Sends, for each stale request in `waits`, the holder's re-notice and the
/// question to the asker's reports_to (`reports_to` resolves it; none, or
/// the holder or asker itself, sends none), each once: a request already
/// notified is the store's same-request no-op. `config` is the project
/// config, for mail retention. Returns the ids sent by this call.
pub fn notify_stale(
    store: &mut Store,
    config: &Value,
    waits: &[WaitingLeaseRequest],
    reports_to: &dyn Fn(&str) -> Option<String>,
    now: u64,
) -> Result<Vec<String>, GraphError> {
    let mut sent = Vec::new();
    let retention = retention(config)?;
    let hold_days = human_hold_days(config)?;
    for w in waits.iter().filter(|w| w.stale) {
        let data = json!({
            "kind": "lease_request_waiting",
            "request": w.message_id,
            "lease": w.lease,
            "path": w.path,
            "requester": w.requester,
            "holder": w.holder,
            "sent_at": w.sent_at,
        });
        let holder = Outgoing {
            message_id: holder_notice_id(&w.message_id),
            context_id: Some(lease_request_context_of(&w.lease, &w.requester)),
            kind: mdkg_session::mail::NOTICE_KIND.to_string(),
            sender: w.requester.clone(),
            via: Some(NOTICE_VIA.to_string()),
            sender_mailboxes: vec![w.requester.clone()],
            to: To::Mailboxes(vec![w.holder.clone()]),
            reference_ids: vec![w.message_id.clone()],
            parts: json!([
                {"kind": "text", "text": format!(
                    "A lease request sent to you at {} is still unanswered, and your lease {} \
                     still holds what it asks for. Answer it with `msg send --reply-to {}`, \
                     or release the lease.",
                    w.sent_at, w.lease, w.message_id
                )},
                {"kind": "data", "mediaType": "application/json", "data": data},
            ]),
            retention,
            human_hold_days: hold_days,
            now_ms: now,
        };
        if send_once(store, &holder)? {
            sent.push(holder.message_id);
        }
        let Some(to) = reports_target(w, reports_to) else {
            continue;
        };
        let up = Outgoing {
            message_id: reports_to_notice_id(&w.message_id),
            context_id: Some(reports_to_notice_id(&w.message_id)),
            kind: "question".to_string(),
            sender: w.requester.clone(),
            via: Some(NOTICE_VIA.to_string()),
            sender_mailboxes: vec![w.requester.clone()],
            to: To::Mailboxes(vec![to]),
            reference_ids: vec![w.message_id.clone()],
            parts: json!([
                {"kind": "text", "text": format!(
                    "A lease request {} sent to {} at {} is still unanswered, and {} still \
                     holds the lease. The data part names the lease and path.",
                    w.requester, w.holder, w.sent_at, w.holder
                )},
                {"kind": "data", "mediaType": "application/json", "data": data},
            ]),
            retention,
            human_hold_days: hold_days,
            now_ms: now,
        };
        if send_once(store, &up)? {
            sent.push(up.message_id);
        }
    }
    Ok(sent)
}

/// Where the question about request `w` goes: the asker's reports_to, as
/// `reports_to` resolves it, unless that's no one, the holder or the asker.
fn reports_target(
    w: &WaitingLeaseRequest,
    reports_to: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    reports_to(&w.requester).filter(|t| *t != w.holder && *t != w.requester)
}

/// Whether a stale request in `waits` still lacks a notice [`notify_stale`]
/// sends: the holder's re-notice, or the question to the asker's
/// reports_to when there is one. So a pair whose second send failed is
/// still due. A read that holds the store only to read asks this before
/// opening it to write. Reads purely on a store set for pure reads, as a
/// read-only one is.
pub fn notices_due(
    store: &mut Store,
    waits: &[WaitingLeaseRequest],
    reports_to: &dyn Fn(&str) -> Option<String>,
    now: u64,
) -> Result<bool, GraphError> {
    for w in waits.iter().filter(|w| w.stale) {
        let mut ids = vec![holder_notice_id(&w.message_id)];
        if reports_target(w, reports_to).is_some() {
            ids.push(reports_to_notice_id(&w.message_id));
        }
        for id in ids {
            match store.message(&id, now) {
                Ok(_) => {}
                Err(mdkg_coord_sqlite::mail::MailError::UnknownMessage(_)) => return Ok(true),
                Err(e) => return Err(mail_error(e)),
            }
        }
    }
    Ok(false)
}

/// Every lease request still waiting, each marked stale against
/// `threshold_ms`, which the interface reads from its settings only when
/// one waits. Reads only: a read command (`agents status`) reports with
/// this on its read-only store and sends nothing.
pub fn report(
    store: &mut Store,
    now: u64,
    threshold_ms: &dyn Fn() -> u64,
) -> Result<Vec<WaitingLeaseRequest>, GraphError> {
    let mut waits = waiting(store, now, u64::MAX)?;
    if waits.is_empty() {
        return Ok(waits);
    }
    let threshold = threshold_ms();
    for w in &mut waits {
        w.stale = w.waiting_ms >= threshold;
    }
    Ok(waits)
}

/// [`report`] on the store file at `path`, opened read-only, so the read
/// writes nothing and makes nothing beside it: `agents status`' read. No
/// store there: none wait. Its errors name the graph root `root`, and the
/// threshold is read from `config` (the effective config) only when one
/// waits ([`stale_after_ms`]).
pub fn report_at(
    path: &Path,
    root: &Path,
    now: u64,
    config: &Value,
) -> Result<Vec<WaitingLeaseRequest>, GraphError> {
    let Some(mut store) =
        Store::open_read_only(path).map_err(|e| crate::store::store_error_in(e, Some(root)))?
    else {
        return Ok(Vec::new());
    };
    report(&mut store, now, &|| stale_after_ms(config))
}

/// The lazy check where a writer already runs, the one implementation
/// behind each such site (no timer): the holder's and the asker's turn
/// admission (the launcher's inbox read). Read commands only [`report`].
/// On `store`, as the read opened it (pure or read-only is fine), it
/// finds the lease requests still waiting ([`report`]). When a stale
/// one's notices aren't all sent, it opens a writable store with `writer`
/// (`None`: this read can't write, so it sends nothing) and sends them
/// ([`notify_stale`]), with the mail retention and reports_to from the
/// graph's committed config at `root`. Returns the waiting requests.
pub fn check(
    store: &mut Store,
    root: &Path,
    now: u64,
    threshold_ms: &dyn Fn() -> u64,
    writer: &mut dyn FnMut() -> Result<Option<Store>, GraphError>,
) -> Result<Vec<WaitingLeaseRequest>, GraphError> {
    let waits = report(store, now, threshold_ms)?;
    if !waits.iter().any(|w| w.stale) {
        return Ok(waits);
    }
    let (config, agents) = committed(root)?;
    let reports_to = |asker: &str| {
        agents
            .iter()
            .find(|(name, _)| name == asker)
            .map(|(_, to)| to.clone())
    };
    if notices_due(store, &waits, &reports_to, now)?
        && let Some(mut writable) = writer()?
    {
        notify_stale(&mut writable, &config, &waits, &reports_to, now)?;
    }
    Ok(waits)
}

/// A failed [`check`] as its read reports it: a warning, never the read's
/// error.
pub fn check_warning(e: GraphError) -> mdkg_format::Diagnostic {
    let mut d = *e.diagnostic;
    d.severity = mdkg_format::Severity::Warning;
    d.message = format!("waiting lease requests weren't checked: {}", d.message);
    d
}

/// The graph's committed project config (for mail retention) and each
/// committed agent's reports_to (`orchestrator` when it names none), never
/// a user or local layer. Names that aren't mailboxes, or look like
/// credentials, are left out.
fn committed(root: &Path) -> Result<(Value, Vec<(String, String)>), GraphError> {
    let (authority, records) = crate::agents::definition::committed_records(root)?;
    let usable = |name: &str| check_mailbox(name).is_ok() && !looks_secret(name);
    let agents = records
        .into_iter()
        .filter(|(name, _)| usable(name))
        .map(|(name, record)| {
            let to = Some(record.reports_to)
                .filter(|to| usable(to))
                .unwrap_or_else(|| "orchestrator".into());
            (name, to)
        })
        .collect();
    Ok((authority.config, agents))
}

/// Sends `out` unless it was sent before; whether this call stored it.
fn send_once(store: &mut Store, out: &Outgoing) -> Result<bool, GraphError> {
    let (_, again) = store.send(out).map_err(mail_error)?;
    Ok(!again)
}

#[cfg(test)]
mod tests {
    use mdkg_coord::{Command, Mode, Scope};
    use mdkg_coord_sqlite::mail::{Retention, To};
    use mdkg_coord_sqlite::{Store, Upgrade};

    use super::*;

    const MIN: u64 = 60_000;
    const T0: u64 = 1_000_000;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn store() -> (Scratch, Store) {
        let dir =
            std::env::temp_dir().join(format!("mdkg-leasewait-{}", mdkg_format::Uuid7::now()));
        let store = Store::open_with(
            &dir.join("mdkg").join("coord.sqlite"),
            24 * 60 * MIN,
            Upgrade::Allow,
        )
        .expect("store");
        (Scratch(dir), store)
    }

    /// `holder` claims `scope` at T0; the lease's id.
    fn hold(store: &mut Store, holder: &str, scope: &str) -> String {
        store
            .execute(&Command::Claim {
                owner: holder.into(),
                scope: Scope::new(scope),
                mode: Mode::Exclusive,
                now: T0,
                request: None,
                node: None,
                branch: None,
            })
            .expect("claim");
        let state = store.coordinator().expect("state");
        state
            .leases()
            .find(|l| l.owner == holder && l.scope.as_str() == scope)
            .expect("lease")
            .id
            .to_string()
    }

    #[allow(clippy::too_many_arguments)]
    fn send(
        store: &mut Store,
        id: &str,
        kind: &str,
        from: &str,
        to: &str,
        context: &str,
        refs: &[&str],
        now: u64,
    ) {
        store
            .send(&Outgoing {
                message_id: id.into(),
                context_id: Some(context.into()),
                kind: kind.into(),
                sender: from.into(),
                via: None,
                sender_mailboxes: vec![from.into()],
                to: To::Mailboxes(vec![to.into()]),
                reference_ids: refs.iter().map(|r| r.to_string()).collect(),
                parts: json!([{"kind": "text", "text": "x"}]),
                retention: Retention::Durable,
                human_hold_days: 7,
                now_ms: now,
            })
            .expect("send");
    }

    /// `asker` asks `holder` about `lease` at `now`, as `lease request` does.
    fn ask(store: &mut Store, id: &str, asker: &str, holder: &str, lease: &str, now: u64) {
        let context = lease_request_context_of(lease, asker);
        send(store, id, "question", asker, holder, &context, &[], now);
    }

    fn reports_to(agent: &str) -> Option<String> {
        (agent == "asker").then(|| "lead".to_string())
    }

    fn config() -> Value {
        json!({})
    }

    fn mailbox(store: &mut Store, who: &str) -> Vec<(String, String, Option<String>)> {
        store
            .inbox(&mdkg_coord_sqlite::mail::InboxQuery {
                mailboxes: vec![who.into()],
                all: true,
                now_ms: T0 + 100 * MIN,
                ..Default::default()
            })
            .expect("inbox")
            .messages
            .into_iter()
            .map(|m| (m.message_id, m.kind, m.via))
            .collect()
    }

    #[test]
    fn the_threshold_is_a_config_key_with_a_fifteen_minute_default() {
        assert_eq!(stale_after_ms(&json!({})), 15 * MIN);
        assert_eq!(
            stale_after_ms(
                &json!({"orchestration": {"lease_requests": {"stale_after_minutes": 40}}})
            ),
            40 * MIN
        );
        // Not a whole number of minutes: the default stands.
        assert_eq!(
            stale_after_ms(
                &json!({"orchestration": {"lease_requests": {"stale_after_minutes": "x"}}})
            ),
            15 * MIN
        );
    }

    #[test]
    fn a_request_past_the_threshold_notifies_each_side_once() {
        let (_dir, mut store) = store();
        let lease = hold(&mut store, "holder", "src/lib.rs");
        ask(&mut store, "q1", "asker", "holder", &lease, T0 + MIN);

        // Before the threshold: waiting, not stale, and nothing is sent.
        let early = waiting(&mut store, T0 + 15 * MIN, 15 * MIN).unwrap();
        assert_eq!(early.len(), 1);
        assert_eq!(early[0].holder, "holder");
        assert_eq!(early[0].requester, "asker");
        assert_eq!(early[0].lease, lease);
        assert_eq!(early[0].path, "src/lib.rs");
        assert_eq!(early[0].waiting_ms, 14 * MIN);
        assert!(!early[0].stale);
        let sent = notify_stale(&mut store, &config(), &early, &reports_to, T0 + 15 * MIN).unwrap();
        assert!(sent.is_empty());

        // Past it: one re-notice to the holder, one question to reports_to.
        assert!(!notices_due(&mut store, &early, &reports_to, T0 + 15 * MIN).unwrap());
        let late = waiting(&mut store, T0 + 16 * MIN, 15 * MIN).unwrap();
        assert!(late[0].stale);
        assert!(notices_due(&mut store, &late, &reports_to, T0 + 16 * MIN).unwrap());
        let sent = notify_stale(&mut store, &config(), &late, &reports_to, T0 + 16 * MIN).unwrap();
        assert_eq!(sent, [holder_notice_id("q1"), reports_to_notice_id("q1")]);
        assert!(!notices_due(&mut store, &late, &reports_to, T0 + 16 * MIN).unwrap());
        // A later read finds it again, still waiting (the notices sent in
        // the asker's name don't withdraw it), and sends nothing new.
        let later = waiting(&mut store, T0 + 30 * MIN, 15 * MIN).unwrap();
        assert_eq!(later.len(), 1);
        let sent = notify_stale(&mut store, &config(), &later, &reports_to, T0 + 30 * MIN).unwrap();
        assert!(sent.is_empty());

        let holder = mailbox(&mut store, "holder");
        assert_eq!(
            holder,
            [
                ("q1".to_string(), "question".to_string(), None),
                (
                    holder_notice_id("q1"),
                    "notice".to_string(),
                    Some("mdkg".to_string())
                ),
            ]
        );
        let lead = mailbox(&mut store, "lead");
        assert_eq!(
            lead,
            [(
                reports_to_notice_id("q1"),
                "question".to_string(),
                Some("mdkg".to_string())
            )]
        );
        // Neither notice answers the request: it still waits on the holder.
        assert_eq!(
            waiting(&mut store, T0 + 31 * MIN, 15 * MIN).unwrap().len(),
            1
        );
    }

    /// A pair whose second send didn't happen (no reports_to resolved then,
    /// as after a failed write) is still due, and a later check sends only
    /// the missing question.
    #[test]
    fn a_pair_missing_its_question_is_still_due() {
        let (_dir, mut store) = store();
        let lease = hold(&mut store, "holder", "src/lib.rs");
        ask(&mut store, "q1", "asker", "holder", &lease, T0 + MIN);
        let waits = waiting(&mut store, T0 + 20 * MIN, 15 * MIN).unwrap();
        let nobody = |_: &str| None;
        let sent = notify_stale(&mut store, &config(), &waits, &nobody, T0 + 20 * MIN).unwrap();
        assert_eq!(sent, [holder_notice_id("q1")]);
        assert!(!notices_due(&mut store, &waits, &nobody, T0 + 20 * MIN).unwrap());
        assert!(notices_due(&mut store, &waits, &reports_to, T0 + 21 * MIN).unwrap());
        let sent = notify_stale(&mut store, &config(), &waits, &reports_to, T0 + 21 * MIN).unwrap();
        assert_eq!(sent, [reports_to_notice_id("q1")]);
        assert!(!notices_due(&mut store, &waits, &reports_to, T0 + 22 * MIN).unwrap());
    }

    #[test]
    fn an_answered_withdrawn_or_released_request_sends_nothing() {
        let (_dir, mut store) = store();
        let lease = hold(&mut store, "holder", "src/a.rs");
        // Answered by the holder before the threshold.
        ask(&mut store, "qa", "asker", "holder", &lease, T0 + MIN);
        let context = lease_request_context_of(&lease, "asker");
        send(
            &mut store,
            "ra",
            "resolution",
            "holder",
            "asker",
            &context,
            &["qa"],
            T0 + 2 * MIN,
        );
        assert!(
            waiting(&mut store, T0 + 60 * MIN, 15 * MIN)
                .unwrap()
                .is_empty()
        );

        // Withdrawn by the asker before the threshold: its own reply to the
        // request, in the request's conversation.
        let withdrawn = hold(&mut store, "holder", "src/w.rs");
        ask(&mut store, "qw", "asker", "holder", &withdrawn, T0 + MIN);
        // The holder's turn list reads the same query, so it drops the
        // request when its asker withdraws it.
        let listed = |store: &mut Store| -> Vec<String> {
            crate::mail::waiting_lease_requests(store, "holder", &|| T0 + 60 * MIN)
                .unwrap()
                .into_iter()
                .map(|r| r.message_id)
                .collect()
        };
        assert_eq!(listed(&mut store), ["qw"]);
        let context = lease_request_context_of(&withdrawn, "asker");
        send(
            &mut store,
            "rw",
            "note",
            "asker",
            "holder",
            &context,
            &["qw"],
            T0 + 2 * MIN,
        );
        assert!(
            waiting(&mut store, T0 + 60 * MIN, 15 * MIN)
                .unwrap()
                .is_empty()
        );
        assert!(listed(&mut store).is_empty());

        // Released before the threshold: the lease no longer holds it.
        let other = hold(&mut store, "holder", "src/b.rs");
        ask(&mut store, "qb", "asker", "holder", &other, T0 + MIN);
        store
            .execute(&Command::Release {
                owner: "holder".into(),
                lease: store
                    .coordinator()
                    .expect("state")
                    .leases()
                    .find(|l| l.id.to_string() == other)
                    .expect("lease")
                    .id
                    .clone(),
                now: T0 + 3 * MIN,
            })
            .expect("release");
        let waits = waiting(&mut store, T0 + 60 * MIN, 15 * MIN).unwrap();
        assert!(waits.is_empty(), "{waits:?}");
        let sent = notify_stale(&mut store, &config(), &waits, &reports_to, T0 + 60 * MIN).unwrap();
        assert!(sent.is_empty());
    }

    #[test]
    fn only_the_askers_own_conversation_counts() {
        let (_dir, mut store) = store();
        let lease = hold(&mut store, "holder", "src/lib.rs");
        // A question in another asker's conversation isn't a request.
        let context = lease_request_context_of(&lease, "intruder");
        send(
            &mut store,
            "q1",
            "question",
            "asker",
            "holder",
            &context,
            &[],
            T0 + MIN,
        );
        // Nor is one to someone who doesn't hold the lease.
        ask(&mut store, "q2", "asker", "bystander", &lease, T0 + MIN);
        assert!(
            waiting(&mut store, T0 + 60 * MIN, 15 * MIN)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn no_reports_to_sends_only_the_holders_re_notice() {
        let (_dir, mut store) = store();
        let lease = hold(&mut store, "holder", "src/lib.rs");
        ask(&mut store, "q1", "loner", "holder", &lease, T0 + MIN);
        let waits = waiting(&mut store, T0 + 20 * MIN, 15 * MIN).unwrap();
        let sent = notify_stale(&mut store, &config(), &waits, &reports_to, T0 + 20 * MIN).unwrap();
        assert_eq!(sent, [holder_notice_id("q1")]);
    }
}
