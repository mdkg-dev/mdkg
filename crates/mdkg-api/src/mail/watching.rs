//! Named watches (`msg wait --watch`): their names, the key of what they
//! select, the position the store keeps for them, and the lease one waiter
//! holds on a mailbox's watch across its loop's arms, kept by its live
//! process between them until it completes the watch; with how many failed
//! handling attempts park a delivery.

use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::watch_cursor as wake_lease;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError, config};
use serde_json::{Value, json};

use super::{InboxQuery, is_name, read_mailboxes, usage};
use crate::store::store_error;

/// Checks a named watch's name (`msg wait --watch`): 1 to 64 of lowercase
/// a-z, 0-9, `.`, `_` and `-`.
pub fn check_watch_name(name: &str) -> Result<(), GraphError> {
    if is_name(name, 64, |c| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
    }) {
        return Ok(());
    }
    Err(
        usage(Code::UsageInvalidArguments, "that isn't a valid watch name")
            .with_hint("a watch name is 1 to 64 of a-z, 0-9, `.`, `_` and `-`"),
    )
}

/// The key of what a watch selects: its one mailbox, the senders and the
/// query's filters, each list sorted. A named watch reads exactly one
/// mailbox (the actor's own unless `--mailbox` names another), so what a
/// key selects never changes with the roles the actor takes or loses:
/// a position kept under it only ever counts mail that key selects.
/// Watches that select different mail get different keys, so neither
/// moves the other's position.
pub fn watch_selection(mailbox: &str, senders: &[String], query: &InboxQuery) -> String {
    let sorted = |list: &[String]| {
        let mut list = list.to_vec();
        list.sort_unstable();
        list.dedup();
        list
    };
    // A watch with a thread, reply or signal predicate selects other mail,
    // so its key says so; one with none keeps the key it always had, and
    // the position kept under it.
    if query.thread.is_some() || query.reply_to.is_some() || query.signal.is_some() {
        return json!([
            4,
            mailbox,
            query.room,
            sorted(&query.kinds),
            sorted(&query.room_kinds),
            sorted(senders),
            query.all,
            query.thread,
            query.reply_to,
            query.signal,
        ])
        .to_string();
    }
    json!([
        3,
        mailbox,
        query.room,
        sorted(&query.kinds),
        sorted(&query.room_kinds),
        sorted(senders),
        query.all,
    ])
    .to_string()
}

/// Checks a typed signal's name (`msg wait --signal`): 1 to 128 of a-z,
/// 0-9, `.`, `_`, `:` and `-`.
pub fn check_signal_name(name: &str) -> Result<(), GraphError> {
    if is_name(name, 128, |c| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | ':' | '-')
    }) {
        return Ok(());
    }
    Err(usage(
        Code::UsageInvalidArguments,
        "that isn't a valid signal name",
    )
    .with_hint("a signal name is 1 to 128 of a-z, 0-9, `.`, `_`, `:` and `-`"))
}

/// The longest one arm of a named watch waits: a longer `timeout` is cut to
/// it, so an arm that stopped looking lapses within it. Between arms the
/// lease stays with its live holder process until it completes the watch.
pub use wake_lease::WATCH_ARM_MAX_SECS;

/// How long this arm can wait before the caller re-arms it.
pub(crate) fn arm_duration(watch: Option<&str>, requested: u64) -> u64 {
    if watch.is_some() {
        requested.min(WATCH_ARM_MAX_SECS)
    } else {
        requested
    }
}

/// The refusal of a watch another waiter holds: until `expires_ms`, or
/// between its arms (`kept`).
fn busy(expires_ms: u64, kept: bool) -> GraphError {
    let hint = if kept {
        "one waiter per mailbox and watch: its holder keeps the lease between its arms \
         until it completes the watch (`done`) or its process is gone"
            .to_owned()
    } else {
        format!(
            "one waiter per mailbox and watch: wait for it to end; its lease lapses at {} \
             unless its process is gone first",
            mdkg_format::time::rfc3339_ms(expires_ms)
        )
    };
    GraphError::conflict(
        Code::MsgWatchBusy,
        "another waiter holds this mailbox's watch of that name, whatever its filter",
    )
    .with_hint(hint)
}

/// Completes the named watch `name` of `actor` on `mailbox` (`msg wait
/// --watch --done`): releases its lease when this process keeps it
/// between arms or when the peer owner matches, so the next waiter takes
/// it at once. Other live leases are `msg.watch_busy`. The actor must read
/// and own the mailbox, a role's only while it holds the role.
pub(super) fn complete_watch(
    store: &mut Store,
    actor: &str,
    mailbox: &str,
    name: &str,
    owner: Option<&str>,
    path: &std::path::Path,
    clock: &dyn Fn() -> u64,
) -> Result<(), GraphError> {
    check_watch_name(name)?;
    read_mailboxes(store, actor, Some(mailbox), clock())?;
    check_watch_owner(actor, mailbox)?;
    let (completed, displaced) = store
        .complete_watch_lease_for_owner(
            mailbox,
            name,
            &wake_lease::LeaseHolder::this_process(),
            owner,
            clock,
        )
        .map_err(store_error)?;
    if displaced {
        mdkg_coord_sqlite::wake::ring_mailboxes(path, [mailbox]);
    }
    match completed {
        wake_lease::LeaseCompleted::Released | wake_lease::LeaseCompleted::Free => Ok(()),
        wake_lease::LeaseCompleted::Busy { expires_ms, kept } => Err(busy(expires_ms, kept)),
    }
}

/// The refusal of a displaced or lapsed arm's delivery.
pub(super) fn fenced_wait() -> GraphError {
    GraphError::conflict(
        Code::MsgWatchFenced,
        "this wait's lease lapsed or another arm took the watch, so it delivers nothing",
    )
    .with_hint("arm the watch again; the mail it would have delivered is still unacked")
}

/// Refuses a named watch the actor doesn't own: only the mailbox's own actor,
/// or the holder of the role it is, takes its watch lease. Reading another's
/// mailbox (a human's, with leave to) gives no lease, so no reader can hold
/// the owner's watch away from them.
pub(super) fn check_watch_owner(actor: &str, mailbox: &str) -> Result<(), GraphError> {
    // A role's mailbox is read only while the role is held, checked first.
    if mailbox == actor || mailbox.starts_with("role:") {
        return Ok(());
    }
    Err(GraphError::conflict(
        Code::MsgNotHolder,
        "only the mailbox's own actor, or its role's holder, holds its named watch",
    )
    .with_hint("watch your own mailbox, or a role you hold with --mailbox role:<name>"))
}

/// Where the named watch `name` of `actor` on `mailbox` resumes, for the
/// mail `senders` and `query` select ([`watch_selection`]): after
/// `query.after` when the watcher says how far it got, which is kept in
/// the store first; else after the position kept last, or from the start
/// of its unacked mail. The actor must read the mailbox (a role's only
/// while it holds the role).
pub fn watch_after(
    store: &mut Store,
    actor: &str,
    mailbox: &str,
    senders: &[String],
    query: &InboxQuery,
    name: &str,
    now_ms: u64,
) -> Result<u64, GraphError> {
    check_watch_name(name)?;
    read_mailboxes(store, actor, Some(mailbox), now_ms)?;
    let watched = watch_selection(mailbox, senders, query);
    match store
        .arm_watch(actor, &watched, name, query.after, now_ms)
        .map_err(store_error)?
    {
        mdkg_coord_sqlite::watch_cursor::Armed::After(after) => Ok(after),
        mdkg_coord_sqlite::watch_cursor::Armed::Ahead { newest } => Err(usage(
            Code::UsageInvalidArguments,
            format!(
                "--after {} is past the newest message, #{newest}",
                query.after.unwrap_or(0)
            ),
        )
        .with_hint("pass the `cursor` a read returned")),
    }
}

/// Check mailbox ownership and atomically arm the lease and cursor. Mixed
/// selections resume at the resolved prefix. A committed transfer rings
/// the displaced waiter on this mailbox.
#[allow(clippy::too_many_arguments)]
pub(super) fn arm_watch(
    store: &mut Store,
    actor: &str,
    mailbox: &str,
    senders: &[String],
    query: &InboxQuery,
    name: &str,
    lease: &mut Lease<'_>,
    timeout: u64,
    clock: &dyn Fn() -> u64,
) -> Result<u64, GraphError> {
    check_watch_name(name)?;
    read_mailboxes(store, actor, Some(mailbox), clock())?;
    check_watch_owner(actor, mailbox)?;
    let selection = watch_selection(mailbox, senders, query);
    let arm = uuid::Uuid::now_v7().simple().to_string();
    match store
        .arm_watch_and_cursor(
            actor,
            mailbox,
            name,
            &arm,
            &wake_lease::LeaseHolder::this_process(),
            &selection,
            query.after,
            timeout.saturating_mul(1000),
            lease.owner,
            clock,
        )
        .map_err(store_error)?
    {
        wake_lease::WatchArmed::Ahead { newest } => Err(usage(
            Code::UsageInvalidArguments,
            format!("--after is past the newest message, #{newest}"),
        )),
        wake_lease::WatchArmed::Busy { expires_ms, kept } => Err(busy(expires_ms, kept)),
        wake_lease::WatchArmed::Held { after, displaced } => {
            lease.arm = Some(arm);
            if displaced {
                mdkg_coord_sqlite::wake::ring_mailboxes(lease.path, [mailbox]);
            }
            Ok(after)
        }
    }
}

/// A named wait and its optional peer generation. Ordinary callers pass just the name.
#[derive(Debug, Clone, Copy)]
pub struct Watch<'a> {
    pub name: Option<&'a str>,
    pub owner: Option<&'a str>,
}

impl<'a> From<Option<&'a str>> for Watch<'a> {
    fn from(name: Option<&'a str>) -> Self {
        Self { name, owner: None }
    }
}

/// A named watch's lease, as [`super::wait`] holds it.
pub(super) struct Lease<'a> {
    pub(super) owner: Option<&'a str>,
    pub(super) path: &'a std::path::Path,
    pub(super) name: &'a str,
    pub(super) mailbox: &'a str,
    /// The arm's id, once armed.
    pub(super) arm: Option<String>,
}

pub(super) fn check_arm(store: &Store, lease: Option<&Lease<'_>>) -> Result<(), GraphError> {
    if let Some(lease) = lease
        && let Some(arm) = &lease.arm
        && store
            .watch_lease(lease.mailbox, lease.name)
            .map_err(store_error)?
            .is_none_or(|row| &row.0 != arm)
    {
        return Err(fenced_wait());
    }
    Ok(())
}

pub(super) fn finish(
    mut store: Store,
    lease: Option<Lease<'_>>,
    waited: Result<super::InboxData, GraphError>,
    timeout: u64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    clock: &dyn Fn() -> u64,
) -> Result<(super::InboxData, Store), GraphError> {
    let Some(Lease {
        name,
        mailbox,
        arm: Some(arm),
        ..
    }) = lease
    else {
        return waited.map(|data| (data, store));
    };
    let cancelled = || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst));
    let delivered: Vec<_> = waited
        .as_ref()
        .map(|data| data.messages.iter().map(|m| m.seq).collect())
        .unwrap_or_default();
    let keep = !cancelled()
        && waited
            .as_ref()
            .err()
            .is_none_or(|e| e.code() == Code::MsgWaitTimeout);
    let ended = store
        .end_watch_lease(mailbox, name, &arm, &delivered, keep, clock)
        .map_err(store_error);
    match finish_lease(waited, ended, cancelled()) {
        Ok(mut data) => {
            data.attempt = Some(wake_lease::attempt_token(name, &arm));
            data.armed_for_secs = Some(timeout);
            Ok((data, store))
        }
        Err(mut e) => {
            if e.code() == Code::MsgWaitTimeout {
                e.diagnostic.facts.armed_for_secs = Some(timeout);
            }
            Err(e)
        }
    }
}

fn finish_lease(
    waited: Result<super::InboxData, GraphError>,
    ended: Result<bool, GraphError>,
    cancelled: bool,
) -> Result<super::InboxData, GraphError> {
    let can_fence = waited
        .as_ref()
        .err()
        .is_none_or(|e| matches!(e.code(), Code::MsgWaitTimeout | Code::MsgWatchFenced));
    if !can_fence {
        return match ended {
            Err(e) if e.code() == Code::StoreDiskFull => Err(e),
            _ => waited,
        };
    }
    if !ended? {
        if !cancelled {
            return Err(fenced_wait());
        }
        if waited.is_ok() {
            return Err(GraphError::conflict(
                Code::ApiDraining,
                "the caller cancelled the wait",
            ));
        }
    }
    waited
}

/// Release this stdio holder's kept leases when its connection ends.
pub fn release_session_watches(
    root: &std::path::Path,
    watches: &std::collections::BTreeSet<(String, String)>,
) {
    if watches.is_empty() {
        return;
    }
    if let Ok(path) = mdkg_coord_sqlite::git::store_path(root)
        && path.is_file()
        && let Ok(mut store) = Store::open_for_repo(root, mdkg_coord_sqlite::DEFAULT_TTL_MS)
    {
        let holder = wake_lease::LeaseHolder::this_process();
        for (mailbox, name) in watches {
            let _ = store.complete_watch_lease(mailbox, name, &holder, mdkg_format::time::now_ms);
        }
    }
}

/// How many failed handling attempts park a delivery (`msg ack
/// --disposition failed`): `coordination.messages.park_after_failures` in
/// the committed config, a whole number from 1 to 1000, 3 by default.
pub fn park_after_failures(config: &Value) -> Result<u64, GraphError> {
    match config.pointer("/coordination/messages/park_after_failures") {
        None => Ok(DEFAULT_PARK_AFTER_FAILURES),
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=1000).contains(n))
            .ok_or_else(|| {
                GraphError::failure(
                    Code::ConfigInvalid,
                    "coordination.messages.park_after_failures must be a whole number from 1 to 1000",
                )
                .at(config::CONFIG_PATH, None)
            }),
    }
}

/// [`park_after_failures`]' default.
pub const DEFAULT_PARK_AFTER_FAILURES: u64 = 3;

/// The store again, after a wait found it replaced (`wake::Woke::Stale`):
/// opened as [`super::open`] or [`super::open_reader`] opened it.
pub(super) fn reopen(
    top: &std::path::Path,
    ttl_ms: u64,
    pure: bool,
    named_watch: bool,
    grace: u32,
    notes: &mut Vec<Diagnostic>,
) -> Result<Store, GraphError> {
    if mdkg_coord_sqlite::store_writes_forbidden() || (pure && !named_watch) {
        let path = mdkg_coord_sqlite::git::store_path(top).map_err(crate::store::git_error)?;
        return Store::open_read_only(&path)
            .map_err(|e| crate::store::store_error_in(e, Some(top)))?
            .ok_or_else(|| {
                GraphError::usage(
                    Code::StoreReadOnly,
                    if mdkg_coord_sqlite::store_writes_forbidden() {
                        "the coordinator store went away during the wait, and --read-only won't create one"
                    } else {
                        "the coordinator store went away during the wait, and --no-mark won't create one"
                    },
                )
            });
    }
    let mut store = crate::store::open_for(top, ttl_ms)?;
    notes.extend(crate::store::upgrade_notices(&store));
    store.set_ack_grace_days(grace);
    if pure {
        store.set_pure_reads();
    }
    Ok(store)
}

/// Reads a page from `store` and revalidates file identity and restore
/// generation before accepting it.
pub(super) enum Seeded {
    Found(super::InboxData),
    Empty,
    Stale,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fetch_verified(
    store: &mut Store,
    generation: u64,
    actor: &str,
    mailbox: Option<&str>,
    senders: &[String],
    query: &InboxQuery,
    clock: &dyn Fn() -> u64,
) -> Result<Seeded, GraphError> {
    let current = |s: &Store| -> Result<bool, GraphError> {
        Ok(s.is_current_file().map_err(store_error)?
            && s.restore_generation().map_err(store_error)? == generation)
    };
    if !current(store)? {
        return Ok(Seeded::Stale);
    }
    let mut q = InboxQuery {
        now_ms: clock(),
        ..query.clone()
    };
    let (inbox, mailboxes) = store
        .inbox_from_for_actor(&q, senders, actor, mailbox, clock)
        .map_err(super::mail_error)?;
    if inbox.messages.is_empty() {
        return Ok(if current(store)? {
            Seeded::Empty
        } else {
            Seeded::Stale
        });
    }
    q.mailboxes = mailboxes;
    let data = super::inbox_data(store, &q, &inbox)?;
    if !current(store)? {
        return Ok(Seeded::Stale);
    }
    Ok(Seeded::Found(data))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_wait(
    store: &mut Store,
    lease: &mut Option<Lease<'_>>,
    wait: &MailWait<'_>,
    top: &std::path::Path,
    ttl_ms: u64,
    pure: bool,
    grace: u32,
    actor: &str,
    mailbox: Option<&str>,
    senders: &[String],
    query: &InboxQuery,
    watch: Option<&str>,
    notes: &std::cell::RefCell<&mut Vec<Diagnostic>>,
    final_drain_used: &mut bool,
    clock: &dyn Fn() -> u64,
) -> Result<super::InboxData, GraphError> {
    use mdkg_coord_sqlite::wake;
    let given_after = query.after.is_some();
    let mut query = query.clone();
    if let (Some(name), Some(watched), Some(lease)) = (watch, mailbox, lease.as_mut()) {
        query.after = Some(arm_watch(
            store,
            actor,
            watched,
            senders,
            &query,
            name,
            lease,
            wait.timeout,
            clock,
        )?);
    }
    let mut generation = store.restore_generation().map_err(store_error)?;
    let mut look = mdkg_coord_sqlite::look::Look::new(wait.path);
    let mut bound = false;
    let mut seed_pending = mdkg_coord_sqlite::store_writes_forbidden();
    let mut expired_reopen_used = false;
    let reopen_store = |used: &mut bool| -> Result<Store, GraphError> {
        let opened = reopen(
            top,
            ttl_ms,
            pure,
            watch.is_some(),
            grace,
            &mut notes.borrow_mut(),
        );
        match opened {
            Err(e) if e.code() == Code::StoreReadIdleWal && wait.timeout > 0 => {
                note_idle(e, &mut notes.borrow_mut());
                wait.readable(notes, used, false)
            }
            opened => opened,
        }
    };
    loop {
        if std::mem::take(&mut seed_pending) {
            if wait
                .cancel
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
            {
                return Err(drained());
            }
            match fetch_verified(store, generation, actor, mailbox, senders, &query, clock)? {
                Seeded::Found(data) => return Ok(data),
                Seeded::Empty if wait.timeout == 0 => {
                    return Err(timed_out(wait.timeout, watch.is_some()));
                }
                Seeded::Empty => {}
                Seeded::Stale if given_after => return Err(cursor_reset()),
                Seeded::Stale
                    if wait.timeout == 0 || std::time::Instant::now() >= wait.deadline =>
                {
                    return Err(timed_out(wait.timeout, watch.is_some()));
                }
                Seeded::Stale => {
                    // Strict reads cannot hold a named watch lease, so no watch re-arm is needed.
                    look.close();
                    bound = false;
                    *store = reopen_store(final_drain_used)?;
                    generation = store.restore_generation().map_err(store_error)?;
                    seed_pending = true;
                    continue;
                }
            }
        }
        let waited = wait.until(notes, final_drain_used, || {
            let q = InboxQuery {
                now_ms: clock(),
                ..query.clone()
            };
            let selection = mdkg_coord_sqlite::look::LookQuery {
                actor,
                mailbox,
                senders,
                query: &q,
            };
            let seen = match look.look(&selection, clock()).map_err(super::look_error) {
                Err(e) if e.code() == Code::StoreReadIdleWal && wait.timeout > 0 => {
                    note_idle(e, &mut notes.borrow_mut());
                    return Ok(None);
                }
                seen => seen?,
            };
            if matches!(seen, mdkg_coord_sqlite::look::Seen::Reset) {
                return Ok(Some(None));
            }
            let mail = matches!(seen, mdkg_coord_sqlite::look::Seen::Mail(_));
            if (mail || !bound)
                && (!store.is_current_file().map_err(store_error)?
                    || store.restore_generation().map_err(store_error)? != generation)
            {
                return Ok(Some(None));
            }
            bound = true;
            check_arm(store, lease.as_ref())?;
            if !mail {
                return Ok(None);
            }
            match fetch_verified(store, generation, actor, mailbox, senders, &q, clock)? {
                Seeded::Found(data) => Ok(Some(Some(data))),
                Seeded::Empty => Ok(None),
                Seeded::Stale => Ok(Some(None)),
            }
        })?;
        match waited {
            wake::Waited::Found(Some(data)) => return Ok(data),
            wake::Waited::Found(None) | wake::Waited::Stale if given_after => {
                return Err(cursor_reset());
            }
            wake::Waited::Found(None) | wake::Waited::Stale if wait.timeout == 0 => {
                return Err(timed_out(wait.timeout, watch.is_some()));
            }
            wake::Waited::Found(None) | wake::Waited::Stale => {
                if std::time::Instant::now() >= wait.deadline
                    && (!matches!(waited, wake::Waited::Stale)
                        || std::mem::replace(&mut expired_reopen_used, true))
                {
                    return Err(timed_out(wait.timeout, watch.is_some()));
                }
                look.close();
                bound = false;
                *store = reopen_store(final_drain_used)?;
                generation = store.restore_generation().map_err(store_error)?;
                seed_pending = mdkg_coord_sqlite::store_writes_forbidden();
                if let (Some(name), Some(watched), Some(lease)) = (watch, mailbox, lease.as_mut()) {
                    let resumed = InboxQuery {
                        after: None,
                        ..query.clone()
                    };
                    query.after = Some(arm_watch(
                        store,
                        actor,
                        watched,
                        senders,
                        &resumed,
                        name,
                        lease,
                        wait.timeout,
                        clock,
                    )?);
                }
            }
            wake::Waited::Stopped
                if wait
                    .cancel
                    .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) =>
            {
                return Err(drained());
            }
            wake::Waited::Deadline | wake::Waited::Stopped => {
                return Err(timed_out(wait.timeout, watch.is_some()));
            }
        }
    }
}

/// One mailbox, deadline and cancel pipe for both phases of a mail wait:
/// waiting for a readable WAL and waiting for a matching delivery.
pub(super) struct MailWait<'a> {
    pub path: &'a std::path::Path,
    pub mailbox: &'a str,
    pub existing_wake_only: bool,
    pub deadline: std::time::Instant,
    pub timeout: u64,
    pub safety_poll: Option<std::time::Duration>,
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
}

impl<'a> MailWait<'a> {
    pub(super) fn lease(&self, watch: Watch<'a>) -> Option<Lease<'a>> {
        Some(Lease {
            name: watch.name?,
            mailbox: self.mailbox,
            path: self.path,
            owner: watch.owner,
            arm: None,
        })
    }

    pub fn until<T>(
        &self,
        notes: &std::cell::RefCell<&mut Vec<Diagnostic>>,
        final_drain_used: &mut bool,
        check: impl FnMut() -> Result<Option<T>, GraphError>,
    ) -> Result<mdkg_coord_sqlite::wake::Waited<T>, GraphError> {
        use mdkg_coord_sqlite::wake::Waiter;

        let mailbox = Some(self.mailbox);
        let mut waiter = if self.existing_wake_only {
            Waiter::arm_for_existing(self.path, mailbox)
        } else {
            Waiter::arm_for(self.path, mailbox)
        }
        .with_safety_poll(self.safety_poll);
        let _bell = self
            .cancel
            .and_then(|flag| crate::sub::CancelBell::on(flag, &mut waiter));
        let stopped = || {
            self.cancel
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        };
        waiter.wait_for_rung_bounded(
            self.deadline,
            self.cancel.map(|_| &stopped as &dyn Fn() -> bool),
            (self.timeout > 0).then_some(final_drain_used),
            &mut |note| {
                let code = crate::wake::code(note);
                let mut notes = notes.borrow_mut();
                if !notes.iter().any(|d| d.code == code) {
                    notes.push(Diagnostic::warning(code, note.message()));
                }
            },
            check,
        )
    }

    /// Arming before the probe covers a commit after the original idle open.
    pub fn readable(
        &self,
        notes: &std::cell::RefCell<&mut Vec<Diagnostic>>,
        final_drain_used: &mut bool,
        given_after: bool,
    ) -> Result<Store, GraphError> {
        use mdkg_coord_sqlite::wake::Waited;
        loop {
            let waited = self.until(notes, final_drain_used, || {
                match Store::open_read_only(self.path) {
                    Err(mdkg_coord_sqlite::StoreError::ReadIdleWal) => Ok(None),
                    opened => opened.map_err(store_error),
                }
            })?;
            match waited {
                Waited::Found(store) => return Ok(store),
                Waited::Deadline => return Err(timed_out(self.timeout, false)),
                Waited::Stopped => return Err(drained()),
                Waited::Stale if given_after => return Err(cursor_reset()),
                Waited::Stale => continue,
            }
        }
    }
}

pub(super) fn note_idle(e: GraphError, notes: &mut Vec<Diagnostic>) {
    if !notes.iter().any(|d| d.code == Code::StoreReadIdleWal) {
        let mut idle = *e.diagnostic;
        idle.severity = mdkg_format::Severity::Info;
        notes.push(idle);
    }
}

pub(super) fn cursor_reset() -> GraphError {
    GraphError::new(
        ErrorKind::Conflict,
        Diagnostic::error(
            Code::ApiCursorReset,
            "the coordinator store was replaced or restored during the wait, so \
             --after counts another store's messages",
        ),
    )
    .with_hint("read once without --after, then wait from the cursor it returns")
}

pub(super) fn drained() -> GraphError {
    GraphError::new(
        ErrorKind::Conflict,
        Diagnostic::error(
            Code::ApiDraining,
            "the wait was stopped: its caller went away, or the server is stopping",
        ),
    )
    .with_hint("wait again with the same --after")
}

pub(super) fn timed_out(timeout: u64, named: bool) -> GraphError {
    GraphError::new(
        ErrorKind::Timeout,
        Diagnostic::error(Code::MsgWaitTimeout, format!("no mail in {timeout}s")),
    )
    .with_hint(if named {
        "wait again with the same --watch and the --after you got to; a named watch \
         reads one mailbox, so watch a role you hold with --mailbox role:<name>"
    } else {
        "wait again with the same --after; if you took a role since, read once without --after"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaced_arm_is_fenced_on_wake_on_delivery_and_on_timeout() {
        let dir = std::env::temp_dir().join(format!("mdkg-fence-{}", mdkg_format::Uuid7::now()));
        let path = dir.join("coord.sqlite");
        let open = || Store::open_with(&path, 1_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        let mut store = open();
        let owner = "0192f3a0-0000-7000-8000-00000000a001";
        for (pid, arm) in [(100, "first"), (101, "replacement")] {
            let holder = wake_lease::LeaseHolder { pid, start: None };
            assert!(matches!(
                store
                    .arm_watch_and_cursor(
                        "box",
                        "box",
                        "loop",
                        arm,
                        &holder,
                        "selection",
                        None,
                        1000,
                        Some(owner),
                        || 1
                    )
                    .unwrap(),
                wake_lease::WatchArmed::Held { .. }
            ));
        }
        let lease = || Lease {
            owner: Some(owner),
            path: &path,
            name: "loop",
            mailbox: "box",
            arm: Some("first".into()),
        };
        assert_eq!(
            check_arm(&store, Some(&lease())).unwrap_err().code(),
            Code::MsgWatchFenced
        );
        drop(store);
        let page = serde_json::from_value(
            serde_json::json!({"mailboxes":["box"],"messages":[],"cursor":0,"more":false}),
        )
        .unwrap();
        for result in [
            Ok(page),
            Err(GraphError::conflict(Code::MsgWaitTimeout, "deadline")),
            Err(fenced_wait()),
        ] {
            assert_eq!(
                finish(open(), Some(lease()), result, 1, None, &|| 2)
                    .unwrap_err()
                    .code(),
                Code::MsgWatchFenced
            );
        }
        let reset = || GraphError::conflict(Code::ApiCursorReset, "cursor changed");
        assert_eq!(
            finish(open(), Some(lease()), Err(reset()), 1, None, &|| 2)
                .unwrap_err()
                .code(),
            Code::ApiCursorReset
        );
        let full = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            None,
        );
        assert_eq!(
            finish_lease(Err(reset()), Err(store_error(full.into())), false)
                .unwrap_err()
                .code(),
            Code::StoreDiskFull
        );
        let held = Lease {
            owner: Some(owner),
            path: &path,
            name: "loop",
            mailbox: "box",
            arm: Some("replacement".into()),
        };
        assert_eq!(
            finish(open(), Some(held), Err(reset()), 1, None, &|| 2)
                .unwrap_err()
                .code(),
            Code::ApiCursorReset
        );
        let (arm, _, expires_ms, _) = open().watch_lease("box", "loop").unwrap().unwrap();
        assert_eq!(arm, "replacement");
        assert_eq!(expires_ms, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Only a mailbox's own actor, or its role's holder, takes its watch
    /// lease; a reader of another's mailbox doesn't.
    #[test]
    fn only_the_mailboxs_owner_takes_its_watch() {
        assert!(check_watch_owner("lane-a", "lane-a").is_ok());
        assert!(check_watch_owner("lane-a", "role:reviewer").is_ok());
        for other in ["human:person", "lane-b", "orchestrator"] {
            let refused = check_watch_owner("lane-a", other).expect_err(other);
            assert_eq!(refused.code(), Code::MsgNotHolder, "{other}");
        }
    }

    #[test]
    fn strict_read_seed_reads_open_handle_and_zero_timeout_is_single_probe() {
        use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
        let dir = std::env::temp_dir().join(format!("mdkg-seed-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let mut writer =
            Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        writer
            .send(&Outgoing {
                message_id: "e1".into(),
                context_id: None,
                kind: "handoff".into(),
                sender: "a".into(),
                via: None,
                sender_mailboxes: vec![],
                to: To::Mailboxes(vec!["b".into()]),
                reference_ids: vec![],
                parts: serde_json::json!([{"kind": "text", "text": "hello"}]),
                retention: Retention::Durable,
                human_hold_days: 7,
                now_ms: 10,
            })
            .unwrap();

        // Case 1: Strict-read opens while writer is live, then writer closes
        // (making a second strict open fail with ReadIdleWal). Seed check on
        // the already-open handle still returns E1 without touching Look.
        let (strict_open, _) = mdkg_coord_sqlite::without_store_writes(|| {
            Store::open_read_only(&path).unwrap().unwrap()
        });
        drop(writer);
        let mut notes = Vec::new();
        let q = InboxQuery {
            unparked: true,
            now_ms: 20,
            ..InboxQuery::default()
        };
        let (res, _) = mdkg_coord_sqlite::without_store_writes(|| {
            super::super::wait(
                strict_open,
                &path,
                &dir,
                60_000,
                true,
                0,
                "b",
                Some("b"),
                &[],
                &q,
                None,
                5,
                None,
                None,
                &mut notes,
                &|| 20,
            )
        });
        let (data, _) = res.expect("seed check must return E1 without reopening Look");
        assert_eq!(data.messages.len(), 1);
        assert_eq!(data.messages[0].message_id, "e1");

        // Case 2: Strict-read zero-timeout empty seed is the sole probe.
        // Reopen writer so strict open succeeds, close writer so a second Look
        // open would fail with ReadIdleWal, and wait with after=999 timeout=0:
        // must return MsgWaitTimeout directly, NOT StoreReadIdleWal from Look!
        let writer2 = Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        let (strict_open2, _) = mdkg_coord_sqlite::without_store_writes(|| {
            Store::open_read_only(&path).unwrap().unwrap()
        });
        drop(writer2);
        let q_empty = InboxQuery {
            after: Some(999),
            unparked: true,
            now_ms: 30,
            ..InboxQuery::default()
        };
        let mut notes2 = Vec::new();
        let (res2, _) = mdkg_coord_sqlite::without_store_writes(|| {
            super::super::wait(
                strict_open2,
                &path,
                &dir,
                60_000,
                true,
                0,
                "b",
                Some("b"),
                &[],
                &q_empty,
                None,
                0,
                None,
                None,
                &mut notes2,
                &|| 30,
            )
        });
        assert_eq!(
            res2.unwrap_err().code(),
            Code::MsgWaitTimeout,
            "zero-timeout strict-read empty seed must not fall through to Look"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fetch_verified_rejects_atomic_path_swap_and_generation_change() {
        use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
        let dir = std::env::temp_dir().join(format!("mdkg-swap-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let mut store = Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        store
            .send(&Outgoing {
                message_id: "m1".into(),
                context_id: None,
                kind: "note".into(),
                sender: "a".into(),
                via: None,
                sender_mailboxes: vec![],
                to: To::Mailboxes(vec!["b".into()]),
                reference_ids: vec![],
                parts: serde_json::json!([{"kind": "text", "text": "hello"}]),
                retention: Retention::Durable,
                human_hold_days: 7,
                now_ms: 10,
            })
            .unwrap();
        let gen0 = store.restore_generation().unwrap();
        let q = InboxQuery {
            now_ms: 20,
            ..InboxQuery::default()
        };

        // Restore-generation mismatch returns Stale.
        assert!(matches!(
            fetch_verified(&mut store, gen0 + 1, "b", Some("b"), &[], &q, &|| 20).unwrap(),
            Seeded::Stale
        ));

        // Atomic path swap AFTER preflight (during inbox_from_for_actor, before
        // inbox_data assembly finishes) must still be rejected as Stale.
        let replacement = dir.join("replacement.sqlite");
        let _other =
            Store::open_with(&replacement, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        drop(_other);
        let calls = std::cell::Cell::new(0u32);
        let swap_after_preflight = || {
            let n = calls.get() + 1;
            calls.set(n);
            if n == 2 {
                std::fs::rename(&replacement, &path).unwrap();
            }
            20
        };
        assert!(matches!(
            fetch_verified(
                &mut store,
                gen0,
                "b",
                Some("b"),
                &[],
                &q,
                &swap_after_preflight
            )
            .unwrap(),
            Seeded::Stale
        ));
        assert_eq!(calls.get(), 2, "preflight passed before swap ran");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stale_strict_seed_at_zero_timeout_is_single_probe_and_preserves_cursor_reset() {
        use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
        let dir = std::env::temp_dir().join(format!("mdkg-stale0-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let writer = Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        let (strict_cursorless, _) = mdkg_coord_sqlite::without_store_writes(|| {
            Store::open_read_only(&path).unwrap().unwrap()
        });
        let (strict_with_after, _) = mdkg_coord_sqlite::without_store_writes(|| {
            Store::open_read_only(&path).unwrap().unwrap()
        });
        drop(writer);

        // Atomically replace store with a fresh live store containing E1.
        let replacement = dir.join("replacement.sqlite");
        let mut live =
            Store::open_with(&replacement, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        live.send(&Outgoing {
            message_id: "e1".into(),
            context_id: None,
            kind: "handoff".into(),
            sender: "a".into(),
            via: None,
            sender_mailboxes: vec![],
            to: To::Mailboxes(vec!["b".into()]),
            reference_ids: vec![],
            parts: serde_json::json!([{"kind": "text", "text": "hello"}]),
            retention: Retention::Durable,
            human_hold_days: 7,
            now_ms: 10,
        })
        .unwrap();
        std::fs::rename(&replacement, &path).unwrap();

        // Cursorless timeout=0 on stale strict seed exits immediately without reopening.
        let q0 = InboxQuery {
            unparked: true,
            now_ms: 20,
            ..InboxQuery::default()
        };
        let mut notes = Vec::new();
        let (res0, _) = mdkg_coord_sqlite::without_store_writes(|| {
            super::super::wait(
                strict_cursorless,
                &path,
                &dir,
                60_000,
                true,
                0,
                "b",
                Some("b"),
                &[],
                &q0,
                None,
                0,
                None,
                None,
                &mut notes,
                &|| 20,
            )
        });
        assert_eq!(res0.unwrap_err().code(), Code::MsgWaitTimeout);

        // Explicit --after at timeout=0 still returns api.cursor_reset.
        let q_after = InboxQuery {
            after: Some(1),
            unparked: true,
            now_ms: 20,
            ..InboxQuery::default()
        };
        let mut notes2 = Vec::new();
        let (res_after, _) = mdkg_coord_sqlite::without_store_writes(|| {
            super::super::wait(
                strict_with_after,
                &path,
                &dir,
                60_000,
                true,
                0,
                "b",
                Some("b"),
                &[],
                &q_after,
                None,
                0,
                None,
                None,
                &mut notes2,
                &|| 20,
            )
        });
        assert_eq!(res_after.unwrap_err().code(), Code::ApiCursorReset);
        drop(live);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn strict_read_reopen_on_idle_wal_does_not_double_borrow_notes() {
        use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
        let dir =
            std::env::temp_dir().join(format!("mdkg-idle-reopen-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        // Minimal git repo so `reopen` can resolve `git::store_path(&dir)`.
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(init.success());
        let path = mdkg_coord_sqlite::git::store_path(&dir).unwrap();
        let writer = Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        let (strict_open, _) = mdkg_coord_sqlite::without_store_writes(|| {
            Store::open_read_only(&path).unwrap().unwrap()
        });
        drop(writer);

        // Replace with a closed (idle-WAL) store so reopen() returns StoreReadIdleWal.
        let replacement = dir.join("idle-replacement.sqlite");
        let rep =
            Store::open_with(&replacement, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        drop(rep);
        std::fs::rename(&replacement, &path).unwrap();
        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        let shm = std::path::PathBuf::from(format!("{}-shm", path.display()));
        std::fs::remove_file(&wal).ok();
        std::fs::remove_file(&shm).ok();

        let q = InboxQuery {
            unparked: true,
            now_ms: 50,
            ..InboxQuery::default()
        };
        // Leg 1 (no writer): reopen() deterministically sees StoreReadIdleWal,
        // must not panic on RefCell double-borrow, notes store.read_idle_wal,
        // enters readable(), and times out cleanly.
        let mut notes = Vec::new();
        let (res, _) = mdkg_coord_sqlite::without_store_writes(|| {
            super::super::wait(
                strict_open,
                &path,
                &dir,
                60_000,
                true,
                0,
                "b",
                Some("b"),
                &[],
                &q,
                None,
                1,
                Some(std::time::Duration::from_millis(50)),
                None,
                &mut notes,
                &|| 50,
            )
        });
        assert_eq!(res.unwrap_err().code(), Code::MsgWaitTimeout);
        assert!(
            notes.iter().any(|d| d.code == Code::StoreReadIdleWal),
            "expected store.read_idle_wal info note: {notes:?}"
        );

        // Leg 2: a writer opening the idle replacement store and sending E1
        // allows readable() + seed to deliver E1 cleanly.
        let writer2 = Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        let (strict_open2, _) = mdkg_coord_sqlite::without_store_writes(|| {
            Store::open_read_only(&path).unwrap().unwrap()
        });
        drop(writer2);
        let replacement2 = dir.join("idle-replacement-2.sqlite");
        let rep2 =
            Store::open_with(&replacement2, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        drop(rep2);
        std::fs::rename(&replacement2, &path).unwrap();
        std::fs::remove_file(&wal).ok();
        std::fs::remove_file(&shm).ok();

        let path_bg = path.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_bg = std::sync::Arc::clone(&done);
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            let mut w =
                Store::open_with(&path_bg, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
            w.send(&Outgoing {
                message_id: "e1-after-idle".into(),
                context_id: None,
                kind: "handoff".into(),
                sender: "a".into(),
                via: None,
                sender_mailboxes: vec![],
                to: To::Mailboxes(vec!["b".into()]),
                reference_ids: vec![],
                parts: serde_json::json!([{"kind": "text", "text": "hello"}]),
                retention: Retention::Durable,
                human_hold_days: 7,
                now_ms: 50,
            })
            .unwrap();
            mdkg_coord_sqlite::wake::ring_mailboxes(&path_bg, ["b"]);
            while !done_bg.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        let mut notes2 = Vec::new();
        let (res2, _) = mdkg_coord_sqlite::without_store_writes(|| {
            super::super::wait(
                strict_open2,
                &path,
                &dir,
                60_000,
                true,
                0,
                "b",
                Some("b"),
                &[],
                &q,
                None,
                5,
                Some(std::time::Duration::from_millis(50)),
                None,
                &mut notes2,
                &|| 50,
            )
        });
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        sender.join().unwrap();
        let (data, _) = res2.expect("idle-WAL reopen must recover E1");
        assert_eq!(data.messages.len(), 1);
        assert_eq!(data.messages[0].message_id, "e1-after-idle");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writable_zero_timeout_replacement_is_single_probe_and_preserves_cursor_reset() {
        use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
        let dir = std::env::temp_dir().join(format!("mdkg-wr0-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let open_orig =
            || Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        let orig_cursorless = open_orig();
        let orig_with_after = open_orig();

        // Replace store with a fresh store containing E1.
        let replacement = dir.join("replacement.sqlite");
        let mut rep =
            Store::open_with(&replacement, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        rep.send(&Outgoing {
            message_id: "e1-rep".into(),
            context_id: None,
            kind: "handoff".into(),
            sender: "a".into(),
            via: None,
            sender_mailboxes: vec![],
            to: To::Mailboxes(vec!["b".into()]),
            reference_ids: vec![],
            parts: serde_json::json!([{"kind": "text", "text": "hello"}]),
            retention: Retention::Durable,
            human_hold_days: 7,
            now_ms: 10,
        })
        .unwrap();
        drop(rep);
        std::fs::rename(&replacement, &path).unwrap();

        // Cursorless writable timeout=0 must exit without reopening replacement.
        let q0 = InboxQuery {
            unparked: true,
            now_ms: 20,
            ..InboxQuery::default()
        };
        let mut notes = Vec::new();
        let res0 = super::super::wait(
            orig_cursorless,
            &path,
            &dir,
            60_000,
            false,
            0,
            "b",
            Some("b"),
            &[],
            &q0,
            None,
            0,
            None,
            None,
            &mut notes,
            &|| 20,
        );
        assert_eq!(res0.unwrap_err().code(), Code::MsgWaitTimeout);

        // Explicit --after at timeout=0 still returns api.cursor_reset.
        let q_after = InboxQuery {
            after: Some(1),
            unparked: true,
            now_ms: 20,
            ..InboxQuery::default()
        };
        let mut notes2 = Vec::new();
        let res_after = super::super::wait(
            orig_with_after,
            &path,
            &dir,
            60_000,
            false,
            0,
            "b",
            Some("b"),
            &[],
            &q_after,
            None,
            0,
            None,
            None,
            &mut notes2,
            &|| 20,
        );
        assert_eq!(res_after.unwrap_err().code(), Code::ApiCursorReset);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn repeated_stale_strict_seeds_stop_cleanly_at_deadline() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-stale-exp-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let writer = Store::open_with(&path, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        let (mut strict_open, _) = mdkg_coord_sqlite::without_store_writes(|| {
            Store::open_read_only(&path).unwrap().unwrap()
        });
        drop(writer);
        let replacement = dir.join("replacement.sqlite");
        let rep =
            Store::open_with(&replacement, 60_000, mdkg_coord_sqlite::Upgrade::Allow).unwrap();
        drop(rep);
        std::fs::rename(&replacement, &path).unwrap();

        let wait = MailWait {
            path: &path,
            mailbox: "b",
            existing_wake_only: true,
            deadline: std::time::Instant::now() - std::time::Duration::from_millis(1),
            timeout: 1,
            safety_poll: None,
            cancel: None,
        };
        let q = InboxQuery {
            unparked: true,
            now_ms: 20,
            ..InboxQuery::default()
        };
        let mut notes_vec = Vec::new();
        let notes = std::cell::RefCell::new(&mut notes_vec);
        let mut used = false;
        let mut lease = None;
        let (res, _) = mdkg_coord_sqlite::without_store_writes(|| {
            run_wait(
                &mut strict_open,
                &mut lease,
                &wait,
                &dir,
                60_000,
                true,
                0,
                "b",
                Some("b"),
                &[],
                &q,
                None,
                &notes,
                &mut used,
                &|| 20,
            )
        });
        assert_eq!(res.unwrap_err().code(), Code::MsgWaitTimeout);
        std::fs::remove_dir_all(&dir).ok();
    }
}
