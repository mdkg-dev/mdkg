//! Mail's reads, as operations: `msg inbox`, `pending`, `digest`,
//! `thread`, `answered`, `list`, `health`, `stats` and `decisions`, and
//! `channel list`. Each is one handler every interface runs through its call: the
//! CLI, MCP and `serve`. A request takes the CLI's arguments by their long
//! names, and a query's or an MCP tool's text forms of them.
//!
//! Over MCP, a call is an agent's own (the MCP rules, 2026-10-21): its
//! inbox is its actor's mailbox only, a page is at most
//! [`MAX_TOOL_PAGE`] messages and [`DEFAULT_TOOL_PAGE`] unasked, a
//! listing marks nothing itself (the server marks what its reply carried
//! once the reply is out), a channel read is a member's, and its sent mail
//! is its own.

use mdkg_coord_sqlite::mail::{InboxQuery, Message, Shown};
use mdkg_coord_sqlite::{Store, mail_list};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report, Transport};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::actor::{self, Outside};
use super::health::{Access, HealthData, StatsData};
use super::{
    ChannelListData, DEFAULT_ACK_GRACE_DAYS, DecisionsData, DigestData, ListData, MessageRecord,
    PendingData, PendingRecord, ThreadData, ack_grace_days, check_kind, check_limit,
    check_limit_named, check_message_id, check_read_mailbox, check_room, check_sender,
    foreign_address, mail_error, message_record, usage,
};
use crate::Call;
use crate::actor::check_mailbox;
use crate::op::{count, failed, flag, list, signed};

mod answered;
mod wait;
pub(crate) use answered::answered;
pub use answered::{Answer, AnsweredData, AnsweredRequest, Ask};
pub use wait::WaitRequest;
pub(crate) use wait::wait;

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InboxData {
    /// Event-stream head from the same transaction; separate from mail cursor.
    #[serde(rename = "event_cursor", skip_serializing_if = "Option::is_none")]
    pub event_cursor: Option<String>,
    /// The mailboxes read.
    pub mailboxes: Vec<String>,
    /// Ascending by sequence, except an unnamed marking `msg wait`, which
    /// puts unacked `handoff` and `question` messages first.
    pub messages: Vec<MessageRecord>,
    /// Pass back as `--after` for the next page. In an unnamed marking
    /// `msg wait` (level-triggered), this is floored at `after` and does not
    /// hold back still-unacked mail (ack returned messages before re-arming).
    /// Covers the mailboxes it was issued for: after taking a role, read once
    /// without `--after` to see the role's backlog.
    pub cursor: u64,
    /// More matched than `--limit` allowed.
    pub more: bool,
    /// With `--lease-requests`: unanswered lease requests about leases the
    /// reader still holds, one per asker and lease, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lease_requests: Vec<super::LeaseRequestRecord>,
    /// From a named watch's wait: the attempt token of this delivery
    /// (`<watch>/<generation>`), which `msg ack --attempt` names to
    /// ack it under the watch's lease or report its handling failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    /// Effective duration of this named watch arm, in seconds.
    #[serde(
        default,
        rename = "armed_for_secs",
        skip_serializing_if = "Option::is_none"
    )]
    pub armed_for_secs: Option<u64>,
}

/// The most messages one page of a mail read over MCP holds.
pub const MAX_TOOL_PAGE: usize = 200;
/// A mail read's page over MCP when it asks for none.
pub const DEFAULT_TOOL_PAGE: usize = 50;

/// Whether the call came through MCP, whose calls are an agent's own.
fn over_mcp(call: &Call) -> bool {
    call.transport() == Transport::Mcp
}

/// What a read's handler returns: its data, or the refusal.
fn report<T>(r: Result<T, GraphError>) -> Report<T> {
    r.map_or_else(failed, Report::ok)
}

/// [`report`] of a read that may carry the warning of a store it could
/// only read ([`read_store`]).
fn warned<T, W: IntoIterator<Item = Diagnostic>>(r: Result<(T, W), GraphError>) -> Report<T> {
    r.map_or_else(failed, |(data, warning)| {
        let mut report = Report::ok(data);
        report.diagnostics.extend(warning);
        report
    })
}

/// The usage refusal for two arguments given together.
fn together(a: &str, b: &str) -> GraphError {
    usage(
        Code::UsageInvalidArguments,
        format!("`{a}` and `{b}` can't be given together"),
    )
}

/// One of an argument and its older name, refusing both.
fn either(
    new: Option<String>,
    old: Option<String>,
    names: (&str, &str),
) -> Result<Option<String>, GraphError> {
    match (new, old) {
        (Some(_), Some(_)) => Err(together(names.0, names.1)),
        (new, old) => Ok(new.or(old)),
    }
}

/// A list argument and its older name, refusing both.
fn either_list(
    new: Vec<String>,
    old: Vec<String>,
    names: (&str, &str),
) -> Result<Vec<String>, GraphError> {
    match (new.is_empty(), old.is_empty()) {
        (false, false) => Err(together(names.0, names.1)),
        (true, _) => Ok(old),
        (false, true) => Ok(new),
    }
}

/// A page over MCP: at most [`MAX_TOOL_PAGE`], refused above it as the
/// tool was; `None` stays unasked.
fn tool_page(limit: Option<i64>, key: &str) -> Result<(), GraphError> {
    if limit.is_some_and(|n| n > MAX_TOOL_PAGE as i64) {
        return Err(usage(
            Code::UsageInvalidArguments,
            format!("`{key}` can be at most {MAX_TOOL_PAGE}"),
        ));
    }
    Ok(())
}

// ------------------------------------------------------------ the store

/// Whether a read leaves the store as it is: asked so, or on a graph open
/// read-only.
pub fn marks_nothing(no_mark: bool) -> bool {
    no_mark || mdkg_coord_sqlite::store_writes_forbidden()
}

/// The store, opened for a read that may mark and purge, keeping acked
/// bodies for the committed grace (the default when the committed config
/// can't be read).
fn store(call: &Call) -> Result<Store, GraphError> {
    refuse_read_only(call)?;
    let store = opened(call, call.graph()?.open_store()?)?;
    call.record_store_notices(&store);
    Ok(with_grace(call, store))
}

/// The store for a read that may mark and purge ([`store`]), or, when the
/// store refuses write access, a read-only handle on it, which creates,
/// upgrades, recovers, purges and marks nothing; then the warning naming
/// the writes it `skipped`. Any other failure to open still fails.
fn read_store(call: &Call, skipped: &str) -> Result<(Store, Option<Diagnostic>), GraphError> {
    refuse_read_only(call)?;
    let (store, writable) = call.graph()?.open_store_or_read_only()?;
    let store = opened(call, store)?;
    call.record_store_notices(&store);
    let store = with_grace(call, store);
    let warning = (!writable).then(|| crate::store::read_only_notice(skipped));
    Ok((store, warning))
}

/// A read-only graph's refusal of a read that may write.
pub(super) fn refuse_read_only(call: &Call) -> Result<(), GraphError> {
    if call.read_only() {
        return Err(crate::kernel::store_error(
            mdkg_coord_sqlite::StoreError::WritesForbidden,
            call.root(),
        ));
    }
    Ok(())
}

pub(super) fn opened(call: &Call, store: Option<Store>) -> Result<Store, GraphError> {
    store.ok_or_else(|| {
        crate::kernel::store_error(mdkg_coord_sqlite::StoreError::WritesForbidden, call.root())
    })
}

/// Acked bodies kept for the committed grace (the default when the
/// committed config can't be read).
fn with_grace(call: &Call, mut store: Store) -> Store {
    store.set_ack_grace_days(
        committed_config(call)
            .and_then(|config| ack_grace_days(&config))
            .unwrap_or(DEFAULT_ACK_GRACE_DAYS),
    );
    store
}

/// The absent-store diagnostic text that a routed read-only inbox also sees.
pub(crate) const NO_STORE_READ_ONLY: &str =
    "this repository has no coordinator store yet, and --read-only won't create one";

/// The store for a read that marks nothing ([`marks_nothing`]): its reads
/// purge nothing and append no record. On a read-only graph it's opened
/// read-only, never created, upgraded or recovered; a store that doesn't
/// exist yet is refused with `store.read_only`, since only a write would
/// make one. A store that refuses write access is read through a
/// read-only handle, with its warning ([`read_store`]).
fn pure_store(call: &Call) -> Result<(Store, Option<Diagnostic>), GraphError> {
    if !mdkg_coord_sqlite::store_writes_forbidden() {
        let (mut store, warning) = read_store(call, "store initialization and upgrade writes")?;
        store.set_pure_reads();
        return Ok((store, warning));
    }
    crate::store::unreachable_store(call.graph()?.store()?)?;
    let store = call.graph()?.open_store()?.ok_or_else(|| {
        GraphError::usage(Code::StoreReadOnly, NO_STORE_READ_ONLY).with_hint(
            "a writing command without --read-only (such as `msg inbox` without --no-mark) creates it; until then there is no mail",
        )
    })?;
    Ok((store, None))
}

/// The store for a read that marks only when asked to.
fn reading_store(call: &Call, no_mark: bool) -> Result<(Store, Option<Diagnostic>), GraphError> {
    if marks_nothing(no_mark) {
        pure_store(call)
    } else {
        Ok((store(call)?, None))
    }
}

/// Reports need no writer, even for initialization. Keep the explicit
/// read-only policy's diagnostic when the store is missing.
fn report_store<T>(
    call: &Call,
    mut read: impl FnMut(&mut Store) -> Result<T, GraphError>,
) -> Result<Option<T>, GraphError> {
    match call.with_read_only_store(&mut read)? {
        None if mdkg_coord_sqlite::store_writes_forbidden() => {
            let (mut store, _) = pure_store(call)?;
            read(&mut store).map(Some)
        }
        data => Ok(data),
    }
}

/// The committed `.mdkg/config.json` the mail settings come from: the
/// authority `config show` reports, never a working-tree file; `null`,
/// keeping every default, while the checkout commits no graph yet.
pub(super) fn committed_config(call: &Call) -> Result<Value, GraphError> {
    mdkg_session::orchestration::config_authority_or_absent_checked(call.root())
        .map_err(mdkg_session::RunError::into_graph_error)
        .map(|found| found.map_or(Value::Null, |authority| authority.config))
}

/// A full message carried by a wire reply, in the form checked by
/// `msg.inbox` when the transport confirms that it wrote the reply.
pub fn delivered_body(message: &serde_json::Value) -> Option<String> {
    message["parts"].as_array()?;
    listed_message(message)
}

pub(crate) fn listed_message(message: &serde_json::Value) -> Option<String> {
    Some(format!(
        "{}/{}/{}",
        message["seq"].as_u64()?,
        message["digest"].as_str()?,
        message["messageId"].as_str()?
    ))
}

/// A listed message as [`Store::mark_shown`] checks it.
fn shown(m: &MessageRecord) -> Shown {
    Shown {
        seq: m.seq,
        message_id: m.message_id.clone(),
        digest: m.digest.clone(),
    }
}

/// Automatic shown marks are best effort except when the store runs out of space.
fn mark_delivered(
    store: &mut Store,
    messages: &[MessageRecord],
    mailboxes: &[String],
    now: u64,
) -> Result<(), GraphError> {
    let listed: Vec<_> = messages.iter().map(shown).collect();
    if let Err(e) = store
        .mark_shown(&listed, mailboxes, now)
        .map_err(super::mail_error)
        && e.code() == Code::StoreDiskFull
    {
        return Err(e);
    }
    Ok(())
}

/// `<seq>/<digest>/<id>` (neither digests nor ids hold a `/`).
fn shown_of(listed: &str) -> Result<Shown, GraphError> {
    let parsed = || {
        let mut parts = listed.splitn(3, '/');
        let seq = parts.next()?.parse().ok()?;
        let digest = parts.next()?.to_string();
        let message_id = parts.next()?.to_string();
        (!digest.is_empty() && !message_id.is_empty()).then_some(Shown {
            seq,
            message_id,
            digest,
        })
    };
    parsed().ok_or_else(|| {
        usage(
            Code::UsageInvalidArguments,
            "--mark-shown takes <seq>/<digest>/<id>",
        )
    })
}

// ------------------------------------------------------------ msg inbox

/// `msg inbox`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InboxRequest {
    /// Read this mailbox instead (yours, a role you hold, or `human:*`).
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Only mail posted to this channel.
    #[serde(default)]
    pub channel: Option<String>,
    /// `channel`'s older name.
    #[serde(default)]
    pub room: Option<String>,
    /// Only these kinds; receipts are left out unless this names `receipt`.
    #[serde(default, deserialize_with = "list")]
    pub kind: Vec<String>,
    /// Channel mail only of these kinds, while direct mail of every kind
    /// still counts.
    #[serde(default, deserialize_with = "list")]
    pub channel_kind: Vec<String>,
    /// `channel_kind`'s older name.
    #[serde(default, deserialize_with = "list")]
    pub room_kind: Vec<String>,
    /// Only mail from these senders.
    #[serde(default, deserialize_with = "list")]
    pub from: Vec<String>,
    /// Only mail after this cursor.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub after: Option<u64>,
    /// At most this many messages (1 or more).
    #[serde(default, deserialize_with = "signed")]
    #[schemars(with = "Option<i64>")]
    pub limit: Option<i64>,
    /// Acked mail too.
    #[serde(default, deserialize_with = "flag")]
    pub all: bool,
    /// List without counting as shown or purging.
    #[serde(default, deserialize_with = "flag")]
    pub no_mark: bool,
    /// Record that exactly these messages reached the reader, each as
    /// `<seq>/<digest>/<id>`; list nothing.
    #[serde(default, deserialize_with = "list")]
    pub mark_shown: Vec<String>,
    /// List without marking, as a normal read: the caller marks what it
    /// delivered once it's out (`mark_shown`).
    #[serde(default, deserialize_with = "flag")]
    pub defer_mark: bool,
    /// Also list the lease requests still waiting on the reader.
    #[serde(default, deserialize_with = "flag")]
    pub lease_requests: bool,
    /// Suppress stale lease-request reminder and escalation writes during
    /// dry-run previews while still listing outstanding lease requests.
    #[serde(default, deserialize_with = "flag")]
    pub no_reminders: bool,
}

/// `msg inbox` on the call's graph, as its actor: the listing, marked
/// shown once listed unless it marks nothing or defers its mark; or, with
/// `mark_shown`, the mark alone.
pub(crate) fn inbox(call: &Call, req: &InboxRequest) -> Report<InboxData> {
    warned(inbox_data(call, req))
}

fn inbox_data(call: &Call, req: &InboxRequest) -> Result<(InboxData, Vec<Diagnostic>), GraphError> {
    let mut req = req.clone();
    if let Some(mailbox) = actor::mcp_mailbox(call) {
        // The actor's own mailbox, never a role it holds; a page the tool
        // sized; marked by the server once its reply is out.
        req.mailbox = Some(mailbox.to_owned());
        tool_page(req.limit, "limit")?;
        if req.mark_shown.is_empty() {
            req.limit = req.limit.or(Some(DEFAULT_TOOL_PAGE as i64));
            req.defer_mark = true;
        }
    }
    let room = either(req.channel.clone(), req.room.clone(), ("channel", "room"))?;
    let room_kinds = either_list(
        req.channel_kind.clone(),
        req.room_kind.clone(),
        ("channel_kind", "room_kind"),
    )?;
    if !req.mark_shown.is_empty() && (req.no_mark || req.defer_mark) {
        return Err(together(
            "mark_shown",
            if req.no_mark { "no_mark" } else { "defer_mark" },
        ));
    }
    if req.no_mark && req.defer_mark {
        return Err(together("no_mark", "defer_mark"));
    }
    let limit = check_limit(req.limit)?;
    let mailbox = req.mailbox.as_deref();
    let actor = actor::reader(call, mailbox)?;
    let mut q = inbox_query(
        room,
        mailbox,
        &req.kind,
        room_kinds,
        &req.from,
        req.after,
        limit,
        req.all,
        call.now_ms(),
    )?;
    // Scoped non-creating read for `--no-mark` reads that cannot trigger
    // lease-request reminder writes (including launcher preview reads): keeps
    // even a cold current-schema WAL store completely free of `-wal`/`-shm`.
    if req.mark_shown.is_empty()
        && req.no_mark
        && (!req.lease_requests || req.no_reminders)
        && !mdkg_coord_sqlite::store_writes_forbidden()
    {
        let clock = || call.now_ms();
        let read = call.with_read_only_store(|store| {
            let (data, _marks) = super::inbox(
                store,
                &actor,
                mailbox,
                &req.from,
                &mut q,
                req.lease_requests,
                &clock,
            )?;
            Ok(data)
        })?;
        let Some(mut data) = read else {
            let mailboxes = mdkg_coord_sqlite::mail_list::select_read_mailboxes(
                vec![actor.clone()],
                &actor,
                mailbox,
            )
            .map_err(super::mail_error)?;
            return Ok((
                InboxData {
                    mailboxes,
                    cursor: q.after.unwrap_or(0),
                    ..InboxData::default()
                },
                Vec::new(),
            ));
        };
        let overdue = crate::mail::overdue::annotate_lazy(&mut data, call.now_ms(), || {
            crate::mail::overdue::resolve_threshold(call)
        });
        return Ok((data, overdue.into_iter().collect()));
    }
    // Marking writes, even on a read-only graph, which refuses it. A
    // `--no-mark` read opens read-only without creating or upgrading a store;
    // a marking listing reads on when the store refuses write access, and
    // marks and purges nothing.
    let (store, warning) = if !req.mark_shown.is_empty() {
        (Some(store(call)?), None)
    } else if req.no_mark && !mdkg_coord_sqlite::store_writes_forbidden() {
        (call.open_read_only_store()?, None)
    } else if marks_nothing(req.no_mark) {
        let (store, warning) = pure_store(call)?;
        (Some(store), warning)
    } else {
        let (store, warning) = read_store(
            call,
            "store initialization, shown marks and due-body purges",
        )?;
        (Some(store), warning)
    };
    let Some(mut store) = store else {
        let mailboxes = mdkg_coord_sqlite::mail_list::select_read_mailboxes(
            vec![actor.clone()],
            &actor,
            mailbox,
        )
        .map_err(super::mail_error)?;
        return Ok((
            InboxData {
                mailboxes,
                cursor: q.after.unwrap_or(0),
                ..InboxData::default()
            },
            Vec::new(),
        ));
    };
    if !req.mark_shown.is_empty() {
        let listed = req
            .mark_shown
            .iter()
            .map(|l| shown_of(l))
            .collect::<Result<Vec<_>, _>>()?;
        return super::mark_shown(&mut store, &actor, mailbox, &listed, &mut q)
            .map(|data| (data, Vec::new()));
    }
    // A turn's inbox read (the launcher asks with `lease_requests`) is
    // where a lease request left waiting past its threshold is noticed,
    // with no timer: before the listing, so a re-notice sent now heads this
    // turn. A read that marks nothing (a digest-shape turn's `no_mark`)
    // checks too: the check's writer opens its own store, never on a
    // read-only graph.
    let checked =
        (req.lease_requests && !req.no_reminders && !mdkg_coord_sqlite::store_writes_forbidden())
            .then(|| check_lease_requests(call, &mut store))
            .transpose()?
            .flatten();
    let clock = || call.now_ms();
    let (mut data, marks) = super::inbox(
        &mut store,
        &actor,
        mailbox,
        &req.from,
        &mut q,
        req.lease_requests,
        &clock,
    )?;
    let overdue = crate::mail::overdue::annotate_lazy(&mut data, call.now_ms(), || {
        crate::mail::overdue::resolve_threshold(call)
    });
    if marks
        && warning.is_none()
        && !marks_nothing(req.no_mark)
        && !req.defer_mark
        && !data.messages.is_empty()
    {
        mark_delivered(&mut store, &data.messages, &data.mailboxes, call.now_ms())?;
    }
    Ok((
        data,
        warning.into_iter().chain(checked).chain(overdue).collect(),
    ))
}

/// The kernel's lazy lease-request check ([`super::leasewait::check`]) for
/// a turn's inbox read: the threshold from every settings layer
/// (`orchestration.lease_requests.stale_after_minutes`), read only when a
/// request waits, and a writable store opened only when a notice is due,
/// never on a read-only graph. A failure is the read's warning.
fn check_lease_requests(call: &Call, store: &mut Store) -> Result<Option<Diagnostic>, GraphError> {
    use super::leasewait;
    let threshold = || {
        crate::config::layered(call.root(), call.env(), crate::config::ref_mode_root)
            .map_or(leasewait::STALE_AFTER_DEFAULT_MINUTES * 60_000, |l| {
                leasewait::stale_after_ms(&l.effective.values)
            })
    };
    let mut writer = || {
        if mdkg_coord_sqlite::store_writes_forbidden() {
            return Ok(None);
        }
        self::store(call).map(Some)
    };
    match leasewait::check(store, call.root(), call.now_ms(), &threshold, &mut writer) {
        Err(e) if e.code() == Code::StoreDiskFull => Err(e),
        result => Ok(result.err().map(leasewait::check_warning)),
    }
}

/// The query an inbox read makes, its names checked.
#[allow(clippy::too_many_arguments)]
fn inbox_query(
    room: Option<String>,
    mailbox: Option<&str>,
    kinds: &[String],
    room_kinds: Vec<String>,
    from: &[String],
    after: Option<u64>,
    limit: Option<usize>,
    all: bool,
    now: u64,
) -> Result<InboxQuery, GraphError> {
    if let Some(r) = &room {
        check_room(r)?;
    }
    if let Some(mailbox) = mailbox {
        check_read_mailbox(mailbox)?;
    }
    for k in kinds.iter().chain(&room_kinds) {
        check_kind(k)?;
    }
    for s in from {
        check_sender(s)?;
    }
    // An empty kind list leaves receipts out and keeps every other kind.
    Ok(InboxQuery {
        mailboxes: Vec::new(),
        room,
        kinds: kinds.to_vec(),
        room_kinds,
        after,
        all,
        limit,
        now_ms: now,
        ..InboxQuery::default()
    })
}

// ------------------------------------------------------------ msg pending

/// `msg pending`'s request.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PendingRequest {
    /// Continue after this store-wide message sequence.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub after: Option<u64>,
    /// The most unanswered messages to return: 1 to 1000 (default 100).
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub limit: Option<u64>,
}

/// `msg pending`: the questions and review requests the actor hasn't
/// answered yet, oldest first.
pub(crate) fn pending(call: &Call, req: &PendingRequest) -> Report<PendingData> {
    let read = || {
        let limit = req.limit.unwrap_or(100);
        if !(1..=1000).contains(&limit) {
            return Err(usage(Code::UsageInvalidArguments, "`limit` is 1 to 1000"));
        }
        let mailbox = actor::mcp_mailbox(call);
        let actor = actor::reader(call, mailbox)?;
        let after = req.after.unwrap_or(0);
        let limit = usize::try_from(limit).unwrap_or(1000);
        let clock = || call.now_ms();
        let data = report_store(call, |store| {
            pending_in(store, &actor, mailbox, after, limit, &clock)
        })?;
        Ok(data.unwrap_or_else(|| PendingData {
            mailboxes: vec![actor],
            messages: Vec::new(),
            cursor: after,
            more: false,
        }))
    };
    report(read())
}

/// The unanswered mail `actor` reads (`msg pending`): up to `limit`
/// messages after store-wide sequence `after`, each with its age.
pub fn pending_data(
    store: &mut Store,
    actor: &str,
    after: u64,
    limit: usize,
    clock: &dyn Fn() -> u64,
) -> Result<PendingData, GraphError> {
    pending_in(store, actor, None, after, limit, clock)
}

fn pending_in(
    store: &mut Store,
    actor: &str,
    mailbox: Option<&str>,
    after: u64,
    limit: usize,
    clock: &dyn Fn() -> u64,
) -> Result<PendingData, GraphError> {
    let (inbox, mailboxes) = store
        .pending_for_actor_in(actor, mailbox, after, limit, clock)
        .map_err(mail_error)?;
    let now = clock();
    Ok(PendingData {
        mailboxes,
        messages: inbox
            .messages
            .iter()
            .map(|m| PendingRecord {
                message: message_record(m),
                age_ms: now.saturating_sub(m.sent_ms),
            })
            .collect(),
        cursor: inbox.cursor,
        more: inbox.more,
    })
}

// ------------------------------------------------------------ msg digest

/// `msg digest`'s request.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DigestRequest {
    /// Read a selected mailbox. Over MCP only the caller's mailbox is
    /// available, including when this field is omitted.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Target rendered size in bytes (1 or more).
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub budget: Option<u64>,
}

/// `msg digest`: the actor's unacked mail, rendered to a size.
pub(crate) fn digest(call: &Call, req: &DigestRequest) -> Report<DigestData> {
    let read = || {
        let budget = req
            .budget
            .unwrap_or(mdkg_session::digest::DIGEST_BUDGET as u64);
        if budget == 0 {
            return Err(usage(Code::UsageInvalidArguments, "`budget` is 1 or more"));
        }
        let mailbox = actor::selected_mailbox(call, req.mailbox.as_deref())?;
        let agent = actor::reader(call, mailbox)?;
        if let Some(mailbox) = mailbox {
            check_read_mailbox(mailbox)?;
        }
        let clock = || call.now_ms();
        if let Some(data) = report_store(call, |store| {
            super::digest(store, agent.clone(), mailbox, budget, &clock)
        })? {
            return Ok(data);
        }
        mail_list::select_read_mailboxes(vec![agent.clone()], &agent, mailbox)
            .map_err(mail_error)?;
        let size = usize::try_from(budget).unwrap_or(usize::MAX);
        let view = mdkg_session::digest_view::compute(&[], size, usize::MAX)
            .map_err(|e| usage(Code::UsageInvalidArguments, e))?;
        Ok(DigestData {
            mailbox: mailbox.map(str::to_owned),
            agent,
            budget,
            event_cursor: None,
            view,
        })
    };
    report(read())
}

// ------------------------------------------------------------ msg thread

/// `msg thread`'s request.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThreadRequest {
    /// A message id (its conversation), the `#N` a listing shows, or a
    /// context id.
    #[serde(default)]
    pub target: Option<String>,
    /// Every message posted to this channel instead, whatever its context.
    #[serde(default)]
    pub channel: Option<String>,
    /// `channel`'s older name.
    #[serde(default)]
    pub room: Option<String>,
    /// Only messages after this cursor.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub after: Option<u64>,
    /// At most this many messages (1 or more), the oldest first.
    #[serde(default, deserialize_with = "signed")]
    #[schemars(with = "Option<i64>")]
    pub limit: Option<i64>,
    /// The newest this many messages (1 or more), listed oldest first.
    #[serde(default, deserialize_with = "signed")]
    #[schemars(with = "Option<i64>")]
    pub tail: Option<i64>,
    /// With `channel`: read it only as a member.
    #[serde(default, deserialize_with = "flag")]
    pub member: bool,
    /// List without counting as shown.
    #[serde(default, deserialize_with = "flag")]
    pub no_mark: bool,
    /// List without marking, as a normal read: the caller marks what it
    /// delivered once it's out.
    #[serde(default, deserialize_with = "flag")]
    pub defer_mark: bool,
}

/// `msg thread`: a conversation's messages, or a channel's, oldest first,
/// marked shown for the reader's own mailboxes once listed unless it marks
/// nothing or defers its mark.
pub(crate) fn thread(call: &Call, req: &ThreadRequest) -> Report<ThreadData> {
    let legacy = req.room.is_some();
    let mut req = req.clone();
    if over_mcp(call) {
        // A member's read of a channel, marked by the server once its
        // reply is out.
        req.member = true;
        req.defer_mark = true;
    }
    let read = thread_data(call, &req);
    if over_mcp(call)
        && let Err(e) = &read
        && matches!(
            e.diagnostic.code,
            Code::RoomUnknown | Code::RoomNotMember | Code::ChannelUnknown | Code::ChannelNotMember
        )
    {
        // One refusal, so neither the channel's existence nor the CLI's
        // join hint shows (the MCP rules, 2026-10-21).
        let code = if legacy {
            Code::RoomNotMember
        } else {
            Code::ChannelNotMember
        };
        return failed(
            GraphError::conflict(code, "you aren't a member of this channel")
                .with_hint("ask a member to add you"),
        );
    }
    warned(read)
}

pub(super) fn thread_message_record(message: Message) -> MessageRecord {
    let mut record = message_record(&message);
    record.text = message.parts.as_ref().map(super::body_text);
    record.nodes = message.nodes;
    record
}

fn thread_data(
    call: &Call,
    req: &ThreadRequest,
) -> Result<(ThreadData, Option<Diagnostic>), GraphError> {
    let room = either(req.channel.clone(), req.room.clone(), ("channel", "room"))?;
    match (&req.target, &room) {
        (Some(_), Some(_)) => return Err(together("target", "channel")),
        (None, None) => {
            return Err(usage(
                Code::UsageInvalidArguments,
                "give a message or context id, or `channel`",
            ));
        }
        _ => {}
    }
    if req.no_mark && req.defer_mark {
        return Err(together("no_mark", "defer_mark"));
    }
    if req.tail.is_some() && (req.limit.is_some() || req.after.is_some()) {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--tail reads the newest messages: it doesn't combine with --limit or --after",
        )
        .with_hint("page from the start with --limit and --after, or catch up with --tail alone"));
    }
    if over_mcp(call) {
        tool_page(req.limit, "limit")?;
        tool_page(req.tail, "tail")?;
    }
    let limit = check_limit_named(req.limit, "--limit")?;
    let tail = check_limit_named(req.tail, "--tail")?;
    // Pages are bounded, so one read can't materialize a whole long
    // thread or channel in memory.
    if limit.or(tail).is_some_and(|n| n > super::MAX_PAGE) {
        return Err(usage(
            Code::UsageBadLimit,
            format!("a page holds at most {} messages", super::MAX_PAGE),
        )
        .with_hint("page through with --limit and the returned cursor as --after"));
    }
    // `member` reads only a channel: with a message or context it would
    // fail open.
    if req.member && room.is_none() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--member reads a channel: give --channel",
        ));
    }
    // Anyone reads threads; a human must still be one.
    let human = actor::human_actor(call)?;
    if req.no_mark && !mdkg_coord_sqlite::store_writes_forbidden() {
        let reader = req.member.then(|| actor::name(call).to_owned());
        let clock = || call.now_ms();
        let read = call.with_read_only_store(|store| {
            if over_mcp(call)
                && let Some(room) = &room
                && !a_member_itself(call, store, room)?
            {
                return Err(usage(Code::ChannelNotMember, "not a member"));
            }
            super::thread(
                store,
                req.target.as_deref(),
                room.as_deref(),
                reader.as_deref(),
                req.after,
                limit,
                tail,
                &clock,
            )
        })?;
        let Some(data) = read else {
            if let Some(name) = &room {
                if over_mcp(call) || req.member {
                    return Err(usage(Code::ChannelNotMember, "not a member"));
                }
                return Err(usage(
                    Code::ChannelUnknown,
                    format!("unknown channel {name}"),
                ));
            }
            return Err(usage(
                Code::MsgUnknownContext,
                "no message or context has this id",
            ));
        };
        return Ok((data, None));
    }
    let (mut store, warning) = reading_store(call, req.no_mark)?;
    if over_mcp(call)
        && let Some(room) = &room
        && !a_member_itself(call, &mut store, room)?
    {
        // An agent reads only channels it's in itself, not by a role it
        // holds (the MCP rules, 2026-10-21).
        return Err(usage(Code::ChannelNotMember, "not a member"));
    }
    let reader = req.member.then(|| actor::name(call).to_owned());
    let clock = || call.now_ms();
    let data = super::thread(
        &mut store,
        req.target.as_deref(),
        room.as_deref(),
        reader.as_deref(),
        req.after,
        limit,
        tail,
        &clock,
    )?;
    if !marks_nothing(req.no_mark) && !req.defer_mark && !data.messages.is_empty() {
        // The reader's own mailboxes: a human's own, or an agent's and the
        // roles it holds. Best effort, as an inbox's mark.
        let now = call.now_ms();
        let mailboxes = match human {
            Some((human, _)) => Ok(vec![human]),
            None => super::own_mailboxes(&store, actor::name(call), now),
        };
        if let Ok(mailboxes) = mailboxes {
            mark_delivered(&mut store, &data.messages, &mailboxes, now)?;
        }
    }
    Ok((data, warning))
}

/// Whether the call's actor itself, not a role it holds, is a member of
/// `room`.
pub(super) fn a_member_itself(
    call: &Call,
    store: &mut Store,
    room: &str,
) -> Result<bool, GraphError> {
    let actor = actor::name(call);
    let clock = || call.now_ms();
    let mine = super::channel_list(store, actor, true, &clock)?;
    Ok(mine
        .rooms
        .iter()
        .any(|r| r.name == room && r.members.iter().any(|m| m == actor)))
}

// ------------------------------------------------------------ msg list

/// `msg list`'s request.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRequest {
    /// Only these kinds; receipts are left out unless this names `receipt`.
    #[serde(default, deserialize_with = "list")]
    pub kind: Vec<String>,
    /// Mail delivered to these channels' current members, and the posts to
    /// them.
    #[serde(default, deserialize_with = "list")]
    pub channel: Vec<String>,
    /// Mail delivered to these mailboxes.
    #[serde(default, deserialize_with = "list")]
    pub to: Vec<String>,
    /// Only mail from these senders.
    #[serde(default, deserialize_with = "list")]
    pub from: Vec<String>,
    /// The actor's own sent mail, bodies included, newest first.
    #[serde(default, deserialize_with = "flag")]
    pub mine: bool,
    /// `unacked`, `acked` or `any`.
    #[serde(default)]
    pub state: Option<String>,
    /// Only mail after this cursor.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub after: Option<u64>,
    /// Only mail before this cursor: the next page of one's own sent mail.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub before: Option<u64>,
    /// At most this many messages: 1 to 200 (default 50).
    #[serde(default, deserialize_with = "signed")]
    #[schemars(with = "Option<i64>")]
    pub limit: Option<i64>,
    /// For the holder of `role:orchestrator`: this one message, whole.
    #[serde(default)]
    pub body: Option<String>,
}

/// Who reads with `msg list`.
enum Reader {
    /// A person, across every mailbox.
    Person,
    /// The holder of `role:orchestrator`: metadata across this graph's
    /// mailboxes, its lease checked by the store in the read's snapshot.
    Holder(String),
    /// An agent reading its own sent mail, and nobody else's.
    Own(String),
}

/// `msg list`: a person's read across mailboxes, or the role holder's,
/// this graph's mail only and metadata unless `body` names one message;
/// or an agent's own sent mail. The store file is opened read-only, so
/// nothing in it changes.
pub(crate) fn list_mail(call: &Call, req: &ListRequest) -> Report<ListData> {
    let mut req = req.clone();
    if over_mcp(call) {
        // An agent's own sent mail, a page the tool sized.
        if !req.from.is_empty() {
            return failed(together("from", "mine"));
        }
        req.mine = true;
        if let Err(e) = tool_page(req.limit, "limit") {
            return failed(e);
        }
        req.limit = req.limit.or(Some(DEFAULT_TOOL_PAGE as i64));
    }
    report(list_data(call, &req))
}

fn list_data(call: &Call, req: &ListRequest) -> Result<ListData, GraphError> {
    if req.mine && !req.from.is_empty() {
        return Err(together("mine", "from"));
    }
    let reader = list_reader(call, req)?;
    let holder = match &reader {
        Reader::Holder(actor) => Some(actor.clone()),
        Reader::Person | Reader::Own(_) => None,
    };
    if let Some(id) = &req.body {
        if holder.is_none() {
            return Err(usage(
                Code::UsageInvalidArguments,
                "--body is for the holder of role:orchestrator, whose list shows metadata only",
            )
            .with_hint("a person's list, and one's own sent mail, already show each body"));
        }
        check_message_id(id)?;
    }
    if holder.is_some() && req.to.iter().any(|m| foreign_address(m).is_some()) {
        return Err(GraphError::conflict(
            Code::MsgNotHolder,
            "a role read covers only this graph's own mailboxes",
        )
        .with_hint("mail held for another graph is read by a person"));
    }
    let own = matches!(reader, Reader::Own(_));
    let state_name = req
        .state
        .as_deref()
        .unwrap_or(if own { "any" } else { "unacked" });
    let state = mail_list::ListState::parse(state_name).ok_or_else(|| {
        usage(
            Code::UsageInvalidArguments,
            "--state is unacked, acked or any",
        )
    })?;
    let limit = match check_limit(req.limit)? {
        None => mail_list::LIST_DEFAULT,
        Some(n) if n <= mail_list::LIST_MAX => n,
        Some(_) => {
            return Err(usage(
                Code::UsageBadLimit,
                format!("--limit is at most {}", mail_list::LIST_MAX),
            )
            .with_hint("read the next page with --after <cursor>"));
        }
    };
    // As `msg inbox` checks them: a kind no build sends (a typo) would
    // otherwise match nothing and read as no open mail.
    for k in &req.kind {
        check_kind(k)?;
    }
    for s in &req.from {
        check_sender(s)?;
    }
    let senders = match &reader {
        Reader::Own(me) => vec![me.clone()],
        _ => req.from.clone(),
    };
    for channel in &req.channel {
        check_room(channel)?;
    }
    for mailbox in &req.to {
        check_read_mailbox(mailbox)?;
    }
    let q = mail_list::ListQuery {
        kinds: req.kind.clone(),
        channels: req.channel.clone(),
        to: req.to.clone(),
        senders,
        state,
        message: req.body.clone(),
        local_only: holder.is_some(),
        after: req.after.unwrap_or(0),
        before: req.before,
        newest_first: own,
        limit,
        now_ms: call.now_ms(),
    };
    let clock = || call.now_ms();
    super::list(call.graph()?.store()?, &q, holder.as_deref(), &clock)
}

/// Who reads across mailboxes, never from inside an agent's turn: a
/// person, or the holder of `role:orchestrator`, for the store to check
/// its lease in the read's snapshot. An agent that names only itself
/// (`from` itself, or `mine`) reads its own sent mail instead, with no
/// role and inside its turn too.
fn list_reader(call: &Call, req: &ListRequest) -> Result<Reader, GraphError> {
    if actor::human_actor(call)?.is_some() {
        if req.mine {
            return Err(usage(
                Code::UsageInvalidArguments,
                "--mine is an agent's read of its own sent mail",
            )
            .with_hint("a person lists its own sent mail with `--from <its name>`"));
        }
        actor::person_outside_turns(
            call,
            "msg list reads across mailboxes, which only a person may do",
            "msg list is refused inside an agent's turn",
        )?;
        return Ok(Reader::Person);
    }
    let agent = actor::agent(call)?;
    if req.mine || (req.from.len() == 1 && req.from[0] == agent) {
        own_reader(call, &agent)?;
        return Ok(Reader::Own(agent));
    }
    if req.before.is_some() {
        return Err(usage(
            Code::UsageInvalidArguments,
            "--before pages one's own sent mail, newest first",
        )
        .with_hint("page with `--after <cursor>`"));
    }
    actor::role_grant(call, &agent, "msg list")?;
    Ok(Reader::Holder(agent))
}

/// An agent's read of its own sent mail: refused when the caller's
/// `$MDKG_ACTOR` names another actor than the call's, so a turn reads only
/// the mail its own actor sent. Like every actor check, a guard rail.
fn own_reader(call: &Call, agent: &str) -> Result<(), GraphError> {
    if let Some(env) = call.caller().and_then(|c| c.actor.as_deref())
        && !env.trim().is_empty()
        && env != agent
    {
        return Err(usage(
            Code::ApiActorNotAllowed,
            "an agent lists only the mail it sent itself",
        )
        .with_hint("list your own sent mail with `--mine`, as the actor `$MDKG_ACTOR` names"));
    }
    Ok(())
}

// ------------------------------------------------------------ msg health and stats

/// `msg health`'s and `msg stats`' request.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HealthRequest {
    /// Only these agents; each must be one the reader may see.
    #[serde(default, deserialize_with = "list")]
    pub agent: Vec<String>,
}

/// `msg health`: each agent's unacked mail, counted by kind, with the
/// oldest one's age. No body, sender, subject or message id.
pub(crate) fn health(call: &Call, req: &HealthRequest) -> Report<HealthData> {
    report(health_read(call, req, false).map(super::health::health))
}

/// `msg stats`: [`health`] with each agent's unanswered questions and
/// decisions.
pub(crate) fn stats(call: &Call, req: &HealthRequest) -> Report<StatsData> {
    report(health_read(call, req, true).map(super::health::stats))
}

fn health_read(
    call: &Call,
    req: &HealthRequest,
    unanswered: bool,
) -> Result<super::health::Read, GraphError> {
    for name in &req.agent {
        check_mailbox(name)?;
    }
    let path = call.graph()?.store()?;
    crate::store::unreachable_store(path)?;
    // Read-only: never created, upgraded or recovered, and a cold store
    // gets no side files, so a refused reader leaves it as it was. No store
    // yet means no leases and no mail.
    let (reader, access) =
        match call.with_read_only_store(|store| health_access(call, Some(store)))? {
            Some(found) => found,
            None => health_access(call, None)?,
        };
    let agents = super::health::committed_agents(call.root())?;
    let clock = || call.now_ms();
    super::health::read(path, reader, access, agents, &req.agent, unanswered, &clock)
}

/// The reader and why it may read: a person outside an agent's turn, the
/// holder of a live `role:orchestrator` lease, or an actor some agent
/// reports to.
fn health_access(call: &Call, store: Option<&Store>) -> Result<(String, Access), GraphError> {
    use super::health::refused;
    if let Some((person, _)) = actor::human_actor(call)? {
        actor::outside_turns(call, &person).map_err(|why| match why {
            Outside::Unknown("the coordinator can't be identified") => {
                refused("msg health can't identify the coordinator")
            }
            Outside::Unknown(_) => refused("msg health can't identify the working folder"),
            Outside::InATurn => {
                super::turn_active("a person's msg health is refused inside an agent's turn")
            }
        })?;
        return Ok((person, Access::Person));
    }
    let reader = actor::agent(call)?;
    let now = call.now_ms();
    let coordinator = match store {
        Some(store) => store
            .coordinator()
            .map_err(|e| crate::store::store_error_in(e, Some(call.root())))?
            .leases()
            .any(|l| {
                l.owner == reader
                    && l.confirmed
                    && l.status == mdkg_coord::Status::Active
                    && l.deadline > now
                    && l.scope.as_str() == "role:orchestrator"
            }),
        None => false,
    };
    let access = if coordinator {
        Access::Coordinator
    } else {
        Access::ReportsTo
    };
    Ok((reader, access))
}

// ------------------------------------------------------------ msg decisions

/// `msg decisions`' request.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecisionsRequest {
    /// Only decisions after this sequence.
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub after: Option<u64>,
    /// At most this many: 1 to 1000 (default 100).
    #[serde(default, deserialize_with = "count")]
    #[schemars(with = "Option<u64>")]
    pub limit: Option<u64>,
    /// Only these decision messages (at most 1000).
    #[serde(default, deserialize_with = "list")]
    pub message: Vec<String>,
}

/// `msg decisions`: the send-time decision records, as the store keeps
/// them. Human approval and launcher promotion aren't verified here.
pub(crate) fn decisions(call: &Call, req: &DecisionsRequest) -> Report<DecisionsData> {
    let read = || {
        let limit = req.limit.unwrap_or(100);
        if !(1..=1000).contains(&limit) {
            return Err(usage(Code::UsageInvalidArguments, "`limit` is 1 to 1000"));
        }
        if req.message.len() > 1000 {
            return Err(decision_refused("at most 1000 decision IDs"));
        }
        for id in &req.message {
            check_message_id(id)?;
        }
        let path = call
            .graph()
            .and_then(|graph| graph.store())
            .map_err(|_| decision_refused("cannot locate decision store"))?;
        super::decisions(
            path,
            req.after.unwrap_or(0),
            usize::try_from(limit).unwrap_or(1000),
            &req.message,
        )
    };
    report(read())
}

/// A refused decision read.
fn decision_refused(message: &str) -> GraphError {
    usage(Code::UsageInvalidArguments, message)
}

// ------------------------------------------------------------ channel list

/// `channel list`'s request.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelListRequest {
    /// Only channels the actor is a member of.
    #[serde(default, deserialize_with = "flag")]
    pub mine: bool,
}

/// `channel list`: every channel, with its members and the actor's
/// unacked counts.
pub(crate) fn channel_list(call: &Call, req: &ChannelListRequest) -> Report<ChannelListData> {
    let read = || {
        let actor = actor::agent(call)?;
        let clock = || call.now_ms();
        let data = report_store(call, |store| {
            super::channel_list(store, &actor, req.mine, &clock).map(super::channel_list_data)
        })?;
        Ok(data.unwrap_or_else(|| ChannelListData {
            channels: Vec::new(),
            event_cursor: None,
        }))
    };
    report(read())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn thread_returns_each_messages_bound_nodes_in_order() {
        use crate::mail::{Outgoing, Retention, To};
        use mdkg_coord_sqlite::Upgrade;
        use mdkg_coord_sqlite::ledger::{ExpiryPolicy, NodeLink, SendFlow};

        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }

        let dir =
            Scratch(std::env::temp_dir().join(format!("mdkg-thread-{}", uuid::Uuid::now_v7())));
        let mut store =
            Store::open_with(&dir.0.join("coord.sqlite"), 1_000, Upgrade::Allow).expect("store");
        let first = "task-0192f3a4-0000-7000-8000-00000000c105";
        let second = "task-0192f3a4-0000-7000-8000-00000000c104";
        let mut message = Outgoing {
            message_id: "bound".into(),
            context_id: Some("conversation".into()),
            kind: "note".into(),
            sender: "a".into(),
            sender_mailboxes: vec!["a".into()],
            via: None,
            to: To::Mailboxes(vec!["b".into()]),
            reference_ids: vec![],
            parts: json!([{"kind": "text", "text": "hello"}]),
            retention: Retention::Durable,
            human_hold_days: 2,
            now_ms: 1,
        };
        let flow = SendFlow {
            nodes: [first, second, first]
                .map(|id| NodeLink::of(id).expect("node"))
                .into(),
            ..SendFlow::default()
        };
        store
            .send_flow(
                &message,
                &flow,
                &ExpiryPolicy::default(),
                &mut |_, _| Ok(()),
            )
            .expect("send with nodes");
        message.message_id = "unbound".into();
        message.now_ms = 2;
        store.send(&message).expect("send without nodes");

        let data = crate::mail::thread(
            &mut store,
            Some("conversation"),
            None,
            None,
            None,
            None,
            None,
            &|| 3,
        )
        .expect("thread");
        let [bound, unbound] = data.messages.as_slice() else {
            panic!("expected two messages in the thread");
        };
        assert_eq!(bound.message_id, "bound");
        assert_eq!(bound.nodes, [first, second]);
        assert_eq!(unbound.message_id, "unbound");
        assert!(unbound.nodes.is_empty());
    }

    /// A request takes each argument as the CLI binds it, as a query's text
    /// and as an MCP tool's comma-separated text.
    #[test]
    fn a_request_takes_every_interface_s_forms() {
        let typed: InboxRequest = serde_json::from_value(json!({
            "kind": ["note", "question"],
            "from": ["a", "b"],
            "after": 4,
            "limit": -1,
            "all": true,
        }))
        .unwrap();
        let text: InboxRequest = serde_json::from_value(json!({
            "kind": "note,question",
            "from": "a,b",
            "after": "4",
            "limit": "-1",
            "all": "true",
        }))
        .unwrap();
        for r in [typed, text] {
            assert_eq!(r.kind, ["note", "question"]);
            assert_eq!(r.from, ["a", "b"]);
            assert_eq!(r.after, Some(4));
            assert_eq!(r.limit, Some(-1), "the handler refuses it, as the CLI does");
            assert!(r.all);
        }
        let none: InboxRequest = serde_json::from_value(json!({})).unwrap();
        assert!(none.kind.is_empty() && none.after.is_none() && !none.all);
    }

    /// An argument the operation doesn't take, or a value of the wrong
    /// shape, is refused rather than dropped.
    #[test]
    fn a_request_refuses_what_it_doesn_t_take() {
        for wrong in [
            json!({"mailbx": "a"}),
            json!({"after": -3}),
            json!({"all": "yes"}),
            json!({"kind": 5}),
            json!({"kind": [5]}),
        ] {
            assert!(
                serde_json::from_value::<InboxRequest>(wrong.clone()).is_err(),
                "{wrong}"
            );
        }
        assert!(serde_json::from_value::<ThreadRequest>(json!({"mailbox": "a"})).is_err());
    }

    #[test]
    fn a_listed_message_names_its_number_digest_and_id() {
        let s = shown_of("12/sha256:ab/01a").unwrap();
        assert_eq!(
            (s.seq, s.digest.as_str(), s.message_id.as_str()),
            (12, "sha256:ab", "01a")
        );
        for bad in ["12", "x/d/i", "12//i", "12/d/"] {
            assert!(shown_of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_older_argument_name_and_its_new_one_can_t_both_be_given() {
        assert_eq!(
            either(Some("a".into()), None, ("channel", "room")).unwrap(),
            Some("a".into())
        );
        assert_eq!(
            either(None, Some("b".into()), ("channel", "room")).unwrap(),
            Some("b".into())
        );
        assert!(either(Some("a".into()), Some("b".into()), ("channel", "room")).is_err());
        assert!(either_list(vec!["a".into()], vec!["b".into()], ("x", "y")).is_err());
    }
}
