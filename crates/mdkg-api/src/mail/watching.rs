//! Named watches (`msg wait --watch`): their names, the key of what they
//! select, the position the store keeps for them, and the lease one
//! waiter holds on a mailbox's watch across its loop's arms (TWOM-U1K),
//! kept by its live process between them until it completes the watch
//! (TWOM-U1K2); with how many failed handling attempts park a delivery.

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

/// The longest one arm of a named watch waits (TWOM-U1 R1): a longer
/// `timeout` is cut to it, so an arm that stopped looking lapses within
/// it. Between arms the lease stays with its live holder process until
/// it completes the watch.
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

/// Refuses a named watch the actor doesn't own (MAILBOXAUTH): only the
/// mailbox's own actor, or the holder of the role it is, takes its watch
/// lease. Reading another's mailbox (a human's, with leave to) gives no
/// lease, so no reader can hold the owner's watch away from them.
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
    grace: u32,
    notes: &mut Vec<Diagnostic>,
) -> Result<Store, GraphError> {
    if mdkg_coord_sqlite::store_writes_forbidden() {
        let path = mdkg_coord_sqlite::git::store_path(top).map_err(crate::store::git_error)?;
        return Store::open_read_only(&path)
            .map_err(|e| crate::store::store_error_in(e, Some(top)))?
            .ok_or_else(|| {
                GraphError::usage(
                    Code::StoreReadOnly,
                    "the coordinator store went away during the wait, and --read-only won't create one",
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

/// One mailbox, deadline and cancel pipe for both phases of a mail wait:
/// waiting for a readable WAL and waiting for a matching delivery.
pub(super) struct MailWait<'a> {
    pub path: &'a std::path::Path,
    pub mailbox: &'a str,
    pub deadline: std::time::Instant,
    pub timeout: u64,
    pub safety_poll: Option<std::time::Duration>,
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
}

impl MailWait<'_> {
    pub fn until<T>(
        &self,
        notes: &std::cell::RefCell<&mut Vec<Diagnostic>>,
        check: impl FnMut() -> Result<Option<T>, GraphError>,
    ) -> Result<mdkg_coord_sqlite::wake::Waited<T>, GraphError> {
        let mut waiter = mdkg_coord_sqlite::wake::Waiter::arm_for(self.path, Some(self.mailbox))
            .with_safety_poll(self.safety_poll);
        let _bell = self
            .cancel
            .and_then(|flag| crate::sub::CancelBell::on(flag, &mut waiter));
        let stopped = || {
            self.cancel
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        };
        waiter.wait_for_rung(
            self.deadline,
            self.cancel.map(|_| &stopped as &dyn Fn() -> bool),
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
        given_after: bool,
    ) -> Result<Store, GraphError> {
        use mdkg_coord_sqlite::wake::Waited;
        loop {
            let waited = self.until(notes, || match Store::open_read_only(self.path) {
                Err(mdkg_coord_sqlite::StoreError::ReadIdleWal) => Ok(None),
                opened => opened.map_err(store_error),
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

    /// A4 (MAILBOXAUTH): only a mailbox's own actor, or its role's holder,
    /// takes its watch lease; a reader of another's mailbox doesn't.
    #[test]
    fn only_the_mailboxs_owner_takes_its_watch() {
        assert!(check_watch_owner("lane-a", "lane-a").is_ok());
        assert!(check_watch_owner("lane-a", "role:reviewer").is_ok());
        for other in ["human:person", "lane-b", "orchestrator"] {
            let refused = check_watch_owner("lane-a", other).expect_err(other);
            assert_eq!(refused.code(), Code::MsgNotHolder, "{other}");
        }
    }
}
