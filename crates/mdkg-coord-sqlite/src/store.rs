//! The coordinator store: a command journal plus a state snapshot in SQLite.
//!
//! Every write runs in an `IMMEDIATE` transaction, so processes in different
//! worktrees take turns: each loads the state, applies one command, and
//! writes the journal entry, the new state and the lease events together.
//! WAL mode lets readers proceed while a writer holds the lock.

use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mdkg_coord::{Command, Coordinator, Ms, Observation, Outcome, Scope};
use rusqlite::backup::Backup;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

mod save;
mod schema;
pub(crate) mod strict_read;
#[cfg(test)]
use strict_read::note_side_file_created;
use strict_read::{SIDE_FILES_CREATED, hold_wal, strict_read_sides};

use crate::git;
use crate::managed::{LOCAL_CONFIG, MANAGED_KEY};

/// "10" since session abandonment atomically records evidence, cancels
/// resumes and fences claims. An older writer could skip all three.
/// The only addition is session_abandonments. Keep every older row.
///
/// "9" since `session.boot` can atomically persist caller-validated boot
/// dispositions in `session_boot_dispositions`, `queue` adds partial
/// earliest-due indexes (`queue_items_due`, `queue_items_due_all`) for
/// indexed due-time wakeups, and narrowed per-finding fix scopes
/// (`fix_declared_paths`, `verified.watch_paths`, `narrowed_fix_scope`)
/// require scope-aware `repoint`. A binary that predates it would ignore
/// durable boot dispositions, run legacy `repoint` on narrowed findings,
/// and lack the Schema "9" fence, so it must refuse the store. Opening an
/// "8" store upgrades it in place, copying it first and adding
/// `session_boot_dispositions` (plus the partial due indexes when
/// `queue_items` exists); nothing it held changes, and its chain goes on.
///
/// "8" since a named mail watch holds a lease: one waiter per
/// mailbox and watch, its deliveries recorded as attempts, and failed
/// attempts counted toward parking a delivery outside every wait. A
/// binary that predates it would wait without the lease, beside a holder,
/// and deliver parked mail again, so it must refuse the store. Opening a
/// "7" store upgrades it in place, copying it first and adding the
/// `watch_leases`, `watch_attempts`, `msg_failures` and `msg_parked`
/// tables; nothing it held changes, and its chain goes on.
///
/// "7" since a review round can be withdrawn (`review.withdraw`): a `closed`
/// round whose data holds `withdrawn` covers nothing, counts toward no cap
/// and takes no reply. A binary that predates it reads such a round as
/// reviewed range evidence and its writers would complete, import or relay
/// over it, so it must refuse the store. Opening a "6" store upgrades it in
/// place, copying it first; no table changes and nothing it held changes (no
/// round is withdrawn yet, and rounds opened before it carry no `routing`
/// mark), and its chain goes on. A second change that needs a schema fence
/// before this one is released shares "7" (a queue claim's incarnation, and
/// the import provenance on findings): a table change goes in the open's
/// create-or-upgrade step (`finish_open`), a field in an entry's data needs
/// none, and each adds its line here.
///
/// "6" since a lease may be held by a session (`session`, with no TTL):
/// a binary that predates sessions would drop the holder from the state
/// it saves, so a session's end would never release the lease, and its
/// renew would give the lease a TTL that its expiry then ends while the
/// session lives. Opening a "5" store upgrades it in place, copying it
/// first; no table changes, nothing it held changes (no lease names a
/// session yet), and its chain goes on.
///
/// "5" since a lease may name the branch it holds its path on: a binary
/// that predates branches would drop the field from the state it saves,
/// and its claims and edit guards would ignore it. A lease without a
/// branch holds on every branch, as before. Opening a "4" store upgrades
/// it in place, copying it first; no table changes, nothing it held
/// changes, and its chain goes on.
///
/// "4" since the flow tables: a binary that predates them would send, ack and
/// finish work around the flow rules (a `done` skipping its node's gate), so
/// it must refuse the store. Opening a "3" store upgrades it in place,
/// copying it first and adding the tables; nothing it held changes, and its
/// chain goes on.
///
/// "3" since every write appends a record to the `log` chain:
/// a binary that predates the log would change the state without a
/// record, so it must refuse the store. Opening a "1" or "2" store
/// upgrades it in place, adding the table and the chain's genesis record;
/// nothing it held changes.
///
/// "2" since leases carry a `mode`: a binary that predates modes
/// would drop it from the state it saves, turning shared leases exclusive
/// behind the journal's back. A lease or claim without a mode reads as
/// exclusive. There is no way back: an older binary refuses an upgraded
/// store.
pub const SCHEMA_VERSION: &str = "10";

/// How long a lease lasts when the store is created with no other TTL: 2
/// hours.
pub const DEFAULT_TTL_MS: u64 = 2 * 60 * 60 * 1000;

/// Versions this binary upgrades in place on open.
const UPGRADES_FROM: &[&str] = &["1", "2", "3", "4", "5", "6", "7", "8", "9"];

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS journal (
    seq INTEGER PRIMARY KEY,
    command TEXT NOT NULL,
    outcome TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    seq INTEGER NOT NULL,
    coordinator TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY,
    seq INTEGER NOT NULL,
    event TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS log (
    seq INTEGER PRIMARY KEY,
    hash TEXT NOT NULL UNIQUE,
    record TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS log_ledger_settles_by_seq
    ON log(seq DESC) WHERE instr(record, '\"ledger.settle\"') > 0;
CREATE INDEX IF NOT EXISTS log_supervisor_lifecycle_by_seq
    ON log(seq) WHERE instr(record, '\"supervisor.lifecycle\"') > 0;
CREATE INDEX IF NOT EXISTS log_session_transitions_by_session
    ON log(
        CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END,
        CASE WHEN json_valid(record) THEN json_extract(record, '$.body.session') END,
        seq
    )
    WHERE CASE WHEN json_valid(record) THEN json_extract(record, '$.kind') END
        IN ('session.transition', 'log.import');
";

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
    Json(serde_json::Error),
    /// The database was written by a newer, incompatible schema.
    Schema(String),
    /// A `meta` value can't be read (a damaged store).
    BadMeta(String),
    /// The state snapshot doesn't match the journal; run `rebuild`.
    Inconsistent {
        state_seq: i64,
        journal_seq: i64,
    },
    /// Replaying the journal gave a different outcome at this entry.
    ReplayDiverged(i64),
    /// The state snapshot differs from a replay of the journal.
    SnapshotDiffers,
    /// The copy taken before an upgrade couldn't be written: nothing was
    /// upgraded.
    Backup(String),
    /// A restore refused, or failed before changing anything.
    Restore(String),
    /// Opening would upgrade an existing store from `from` to `to`, and
    /// this process may not (see [`Upgrade`]): nothing was changed.
    UpgradeRefused {
        from: String,
        to: String,
    },
    /// Opening would upgrade an existing store from `from` to `to`, which
    /// this process would otherwise do, and its host's switch
    /// ([`REFUSE_UPGRADE_ENV`]) holds it: only the host's activation
    /// upgrades the store. Nothing was changed.
    UpgradeHeld {
        from: String,
        to: String,
    },
    /// Opening would upgrade an existing store from `from` to `to` under a
    /// standalone process's own policy ([`Upgrade::Standalone`]), and the
    /// machine-local config beside the store marks it managed
    /// (`coordination.store.managed`, [`crate::managed`]): only its host's
    /// activation or an explicit `--allow-store-upgrade` upgrades it.
    /// Nothing was changed.
    UpgradeManaged {
        from: String,
        to: String,
    },
    /// The managed-store marker beside the store can't be read as `true`
    /// or `false` ([`crate::managed`]): nothing was opened.
    ManagedMarker(String),
    /// A reader found an upgradeable store and leaves it for a writer.
    ReadUpgradeRequired {
        from: String,
        to: String,
    },
    /// A read-only handle cannot roll back a hot SQLite journal.
    ReadRecoveryRequired(rusqlite::Error),
    /// A `-wal` or `-shm` (most often both) sits beside a store in
    /// rollback mode: a copy or a partial restore left it, since no writer
    /// makes one while the header says rollback. No crash recovery: opening
    /// the store, a writer's or a recovery copy's, could lay a `-wal`'s old
    /// frames over it, so it is neither read nor opened, and only an
    /// operator moving the files aside clears it. Every read
    /// refuses it, a strict (`--read-only`) one and one on a filesystem
    /// without trusted locks included. Nothing was changed.
    StrayWalPair,
    /// A reader found no store, and creates none: only a writer does.
    ReadAbsent,
    /// The record chain can't be written or doesn't verify.
    Log(String),
    /// This process forbade store writes ([`forbid_store_writes`],
    /// `--read-only`), and the command needed one: nothing was written.
    WritesForbidden,
    /// A WAL read would have to create the missing side file. The read
    /// refuses even when the process permits other commands to write.
    ReadWouldCreate(&'static str),
    /// No WAL snapshot was available. A wait can retry after a writer wakes it.
    ReadIdleWal,
    /// A WAL probe cannot rely on this filesystem's POSIX locking.
    ReadLockUnconfirmed,
    /// The machine-local config beside the store routes its checkout to a
    /// store on another machine ([`crate::managed::store_routed`]):
    /// this one is never opened, created, copied or restored.
    Routed,
}

impl StoreError {
    /// Whether this is SQLite's bounded lock wait running out: a writer
    /// held the store's lock throughout, including the idle-WAL probe's
    /// own wait. Reading again later can succeed.
    pub fn is_contended(&self) -> bool {
        matches!(self, StoreError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
            if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Sqlite(e) => {
                write!(f, "coordinator store: {e}")?;
                if self.is_contended() {
                    write!(
                        f,
                        " (bounded lock wait; SQLite does not report the lock holder)"
                    )?;
                }
                Ok(())
            }
            StoreError::Io(e) => write!(f, "coordinator store: {e}"),
            StoreError::Json(e) => write!(f, "coordinator store: {e}"),
            StoreError::Schema(v) => write!(f, "coordinator store has unsupported schema {v}"),
            StoreError::BadMeta(v) => write!(f, "coordinator store has an unreadable {v}"),
            StoreError::Inconsistent {
                state_seq,
                journal_seq,
            } => write!(
                f,
                "coordinator state is at {state_seq} but the journal at {journal_seq}; rebuild it"
            ),
            StoreError::ReplayDiverged(seq) => {
                write!(f, "replaying the journal diverged at entry {seq}")
            }
            StoreError::SnapshotDiffers => write!(
                f,
                "the coordinator's state snapshot differs from a replay of its journal; run rebuild"
            ),
            StoreError::Backup(why) => write!(
                f,
                "couldn't copy the coordinator store before upgrading it, so it wasn't upgraded: {why}"
            ),
            StoreError::Restore(why) => write!(f, "coordinator store not restored: {why}"),
            StoreError::UpgradeRefused { from, to } => write!(
                f,
                "this caller didn't allow store upgrades, so it won't upgrade the existing \
                 coordinator store from {from} to {to}; nothing changed"
            ),
            StoreError::UpgradeManaged { from, to } => write!(
                f,
                "this store is managed ({MANAGED_KEY} in the machine-local {LOCAL_CONFIG} beside \
                 it), so this process won't upgrade it from {from} to {to}; nothing changed, and \
                 only its host's activation or --allow-store-upgrade upgrades it"
            ),
            StoreError::ManagedMarker(why) => write!(
                f,
                "can't read whether this store is managed ({MANAGED_KEY}): {why}"
            ),
            StoreError::UpgradeHeld { from, to } => write!(
                f,
                "this process's host forbids store upgrades ({REFUSE_UPGRADE_ENV} is set), so it \
                 won't upgrade the existing coordinator store from {from} to {to}; nothing \
                 changed, and only the host's activation upgrades it"
            ),
            StoreError::ReadUpgradeRequired { from, to } => write!(
                f,
                "the coordinator store needs an upgrade from {from} to {to}; this read left it unchanged"
            ),
            // Store errors name no command: one copied from here
            // would act on the current folder's repository. The CLI's hint
            // says what to run and with which --root.
            StoreError::ReadRecoveryRequired(error) => write!(
                f,
                "coordinator store needs SQLite journal recovery before this read: {error}; this read left it unchanged"
            ),
            StoreError::StrayWalPair => f.write_str(
                "the coordinator store is in rollback mode with a -wal or -shm beside it, which \
                 a copy or a partial restore left: opening it could read a -wal's old pages over \
                 the store, so it was neither read nor opened for writing, and nothing changed",
            ),
            StoreError::ReadAbsent => {
                f.write_str("coordinator store is absent, and this read creates none")
            }
            StoreError::Log(why) => write!(f, "coordinator log: {why}"),
            StoreError::WritesForbidden => f.write_str(WRITES_FORBIDDEN),
            StoreError::Routed => f.write_str(crate::managed::ROUTED),
            StoreError::ReadIdleWal => f.write_str(READ_IDLE_WAL),
            StoreError::ReadLockUnconfirmed => f.write_str(crate::idle_look::LOCK_UNCONFIRMED),
            StoreError::ReadWouldCreate(missing) => write!(
                f,
                "the coordinator store has no {missing} beside it, and SQLite can't read it \
                 without creating one. This read left the store unchanged"
            ),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        if matches!(&e, rusqlite::Error::SqliteFailure(_, Some(m)) if m == READ_IDLE_WAL) {
            return StoreError::ReadIdleWal;
        }
        if matches!(&e, rusqlite::Error::SqliteFailure(_, Some(m)) if m == STRAY_WAL_SIDE) {
            return StoreError::StrayWalPair;
        }
        if is_writes_forbidden(&e) {
            return StoreError::WritesForbidden;
        }
        if crate::managed::is_routed(&e) {
            return StoreError::Routed;
        }
        if let rusqlite::Error::SqliteFailure(_, Some(m)) = &e
            && let Some(missing) = m.strip_prefix(READ_WOULD_CREATE)
        {
            return StoreError::ReadWouldCreate(if missing == "-wal" { "-wal" } else { "-shm" });
        }
        StoreError::Sqlite(e)
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        StoreError::Json(e)
    }
}

/// Whether opening may upgrade an existing store's schema.
///
/// A branch build run once inside a live repository could upgrade the store
/// every worktree shares, after which the pinned build refused it. The store
/// says who upgrades it, never where a binary sits: a store whose
/// machine-local config marks it managed (`coordination.store.managed`,
/// [`crate::managed`]) is upgraded only by an explicit [`Upgrade::Allow`]
/// (its host's activation, or `--allow-store-upgrade`); any other store by
/// any standalone process ([`Upgrade::Standalone`]). Creating a new store is
/// not an upgrade. A process whose host set [`REFUSE_UPGRADE_ENV`] refuses
/// whatever its flags ([`Upgrade::for_this_process`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Upgrade {
    /// Upgrade an older store, copying it first.
    Allow,
    /// Refuse upgrades with [`StoreError::UpgradeRefused`]. Native SQLite
    /// rollback recovery and WAL-index cache maintenance may still occur.
    #[default]
    Refuse,
    /// Refuse upgrades as [`Upgrade::Refuse`] does, because the host's
    /// switch ([`REFUSE_UPGRADE_ENV`]) holds an upgrade this process would
    /// otherwise make: the refusal is [`StoreError::UpgradeHeld`], naming
    /// the host's activation. Only [`Upgrade::for_this_process`] gives it,
    /// so a caller's own explicit [`Upgrade::Refuse`] is never reported as
    /// the switch's.
    Held,
    /// A standalone process's own policy (the CLI, MCP and serve without
    /// `--allow-store-upgrade`): upgrade an older store as
    /// [`Upgrade::Allow`] does, unless the machine-local config beside it
    /// marks it managed, which refuses with [`StoreError::UpgradeManaged`].
    /// Only [`Upgrade::for_this_process`] gives it.
    Standalone,
}

/// Set by [`allow_store_upgrades`] (`--allow-store-upgrade`).
static UPGRADES_ALLOWED: AtomicBool = AtomicBool::new(false);

/// The host's switch that holds every store upgrade this process would
/// make on its own: set (to anything but empty or `0`), an installed build
/// refuses an older store on a writable open, as `--allow-store-upgrade`
/// does, with [`StoreError::UpgradeHeld`]. A host that upgrades stores
/// only at its own activation (for example, under a machine pause with a
/// receipt) sets it on every mdkg process it starts, which pass it on to
/// theirs: environments are inherited, a supervisor's re-exec keeps it,
/// and the MCP servers a launcher configures get it by name. A host's own
/// explicit [`Upgrade::Allow`] (its activation) still upgrades.
pub const REFUSE_UPGRADE_ENV: &str = "MDKG_REFUSE_STORE_UPGRADE";

/// Whether `value`, [`REFUSE_UPGRADE_ENV`]'s, sets the switch: anything
/// but absent, empty or `0`, so a value like `true` doesn't leave upgrades
/// silently allowed.
fn switch_set(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether this process's host set [`REFUSE_UPGRADE_ENV`], read once: a
/// launcher passes it on by name where a child doesn't inherit its
/// environment, whatever this build would do itself.
pub fn store_upgrade_switch() -> bool {
    static SWITCH: OnceLock<bool> = OnceLock::new();
    *SWITCH.get_or_init(|| switch_set(std::env::var_os(REFUSE_UPGRADE_ENV).as_deref()))
}

thread_local! {
    /// The upgrade policy of the in-process call running on this thread
    /// ([`with_store_upgrade`]); `None` outside one.
    static UPGRADE_IN_SCOPE: std::cell::Cell<Option<Upgrade>> = const { std::cell::Cell::new(None) };
}

/// Runs `f` with `upgrade` as the policy of every store open on this
/// thread that names none ([`Upgrade::in_force`]): a host's call runs its
/// store work in here under its graph's policy, so the opens its
/// operations make on their own (a repository's store for a lease, a
/// record's copy or publish, a mail wait's reopen) follow the call, never
/// this process's policy. Work `f` hands to another thread isn't covered,
/// as with [`without_store_writes`]. Afterwards, the policy is what it was
/// before, a call nested in another's included.
pub fn with_store_upgrade<T>(upgrade: Upgrade, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Upgrade>);
    impl Drop for Restore {
        fn drop(&mut self) {
            UPGRADE_IN_SCOPE.with(|scope| scope.set(self.0));
        }
    }
    let _restore = Restore(UPGRADE_IN_SCOPE.with(|scope| scope.replace(Some(upgrade))));
    f()
}

/// Lets this process upgrade any store, a managed one included
/// (`--allow-store-upgrade`), unless its host's switch holds it.
pub fn allow_store_upgrades() {
    UPGRADES_ALLOWED.store(true, Ordering::SeqCst);
}

/// Whether [`allow_store_upgrades`] was called and the host's switch
/// ([`REFUSE_UPGRADE_ENV`]) isn't set, so a process can pass
/// `--allow-store-upgrade` on to the mdkg processes it starts. Under the
/// switch it passes nothing on: the switch, which its children inherit,
/// would refuse the flag anyway.
pub fn store_upgrades_allowed() -> bool {
    UPGRADES_ALLOWED.load(Ordering::SeqCst) && !store_upgrade_switch()
}

/// What a refused write says, and the marker [`open_durable`] puts in the
/// SQLite error it returns, so `?` turns it into
/// [`StoreError::WritesForbidden`].
const WRITES_FORBIDDEN: &str = "this command would write the coordinator store, and --read-only forbids that; nothing was written";

#[cfg(not(test))]
static WRITES_FORBIDDEN_HERE: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static WRITES_FORBIDDEN_HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Forbids every coordinator store write for the rest of this process
/// (`--read-only`): opening a store for writing, creating, upgrading,
/// recovering, restoring or copying one, and recording an observation are
/// refused with [`StoreError::WritesForbidden`] before anything is
/// written. Read-only opens ([`Store::open_read_only`],
/// [`Store::open_raw_read_only`]) still work, and never checkpoint; one of
/// a WAL store with both side files absent returns [`StoreError::ReadIdleWal`].
/// A single missing side file gives [`StoreError::ReadWouldCreate`].
/// There is no way back: a reader can't turn writes on again.
pub fn forbid_store_writes() {
    #[cfg(not(test))]
    WRITES_FORBIDDEN_HERE.store(true, Ordering::SeqCst);
    #[cfg(test)]
    WRITES_FORBIDDEN_HERE.with(|f| f.set(true));
}

thread_local! {
    /// [`without_store_writes`] is running on this thread.
    static WRITES_FORBIDDEN_IN_SCOPE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with every store write forbidden on this thread, exactly as
/// [`forbid_store_writes`] forbids them for the rest of a process: the
/// same refusals, and the same strict reads. A library host's read-only
/// graph runs its store work in here, so it and the CLI's `--read-only`
/// are one mechanism. Work `f` hands to another thread isn't covered.
/// Afterwards, writes are as they were before.
///
/// Returns `f`'s result and the side files `f`'s strict reads saw appear
/// (see [`take_side_files_created`]), so the caller reports them with the
/// work that made them. What the thread had recorded before is left for
/// its own taker.
pub fn without_store_writes<T>(f: impl FnOnce() -> T) -> (T, Vec<SideFileCreated>) {
    struct Restore {
        forbidden: bool,
        outer: Vec<SideFileCreated>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            WRITES_FORBIDDEN_IN_SCOPE.with(|scope| scope.set(self.forbidden));
            let outer = std::mem::take(&mut self.outer);
            SIDE_FILES_CREATED.with(|all| {
                let mut all = all.borrow_mut();
                // On a panic in `f`, what it recorded stays after the
                // earlier record instead of being lost.
                let inner = std::mem::replace(&mut *all, outer);
                all.extend(inner);
            });
        }
    }
    let restore = Restore {
        forbidden: WRITES_FORBIDDEN_IN_SCOPE.with(|scope| scope.replace(true)),
        outer: take_side_files_created(),
    };
    let value = f();
    let created = take_side_files_created();
    drop(restore);
    (value, created)
}

/// Whether store writes are forbidden here: [`forbid_store_writes`] was
/// called in this process (in tests, on this thread), or this thread is
/// inside [`without_store_writes`].
pub fn store_writes_forbidden() -> bool {
    if WRITES_FORBIDDEN_IN_SCOPE.with(std::cell::Cell::get) {
        return true;
    }
    #[cfg(not(test))]
    return WRITES_FORBIDDEN_HERE.load(Ordering::SeqCst);
    #[cfg(test)]
    return WRITES_FORBIDDEN_HERE.with(std::cell::Cell::get);
}

/// Whether [`forbid_store_writes`] forbade store writes for this whole
/// process (`--read-only`), not just a [`without_store_writes`] scope.
pub(crate) fn process_forbids_store_writes() -> bool {
    #[cfg(not(test))]
    return WRITES_FORBIDDEN_HERE.load(Ordering::SeqCst);
    #[cfg(test)]
    return WRITES_FORBIDDEN_HERE.with(std::cell::Cell::get);
}

/// Refuses a store write once [`forbid_store_writes`] was called.
pub(crate) fn may_write() -> Result<(), StoreError> {
    if store_writes_forbidden() {
        Err(StoreError::WritesForbidden)
    } else {
        Ok(())
    }
}

fn writes_forbidden_error() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
        Some(WRITES_FORBIDDEN.to_string()),
    )
}

fn is_writes_forbidden(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(code, Some(message))
        if code.extended_code == rusqlite::ffi::SQLITE_READONLY && message == WRITES_FORBIDDEN)
}

impl Upgrade {
    /// This process's policy, decided in one place from what its host
    /// said, never from where its binary is: held ([`Upgrade::Held`])
    /// under the host's switch ([`REFUSE_UPGRADE_ENV`]); allowed after
    /// [`allow_store_upgrades`]; else [`Upgrade::Standalone`], which the
    /// store's own marker decides. Every interface's own decision comes
    /// from here: the CLI, MCP and serve (their graph options), and
    /// [`Store::open`] outside any in-process call ([`Upgrade::in_force`]).
    pub fn for_this_process() -> Self {
        Self::of(
            UPGRADES_ALLOWED.load(Ordering::SeqCst),
            store_upgrade_switch(),
        )
    }

    /// The process policy for a host that did (`flagged`) or didn't allow
    /// upgrades, under its switch or not.
    fn of(flagged: bool, switch: bool) -> Self {
        match (flagged, switch) {
            (_, true) => Upgrade::Held,
            (true, false) => Upgrade::Allow,
            (false, false) => Upgrade::Standalone,
        }
    }

    /// The policy a store open that names none follows ([`Store::open`],
    /// [`Store::open_for_repo`]): the in-process call's on this thread
    /// ([`with_store_upgrade`], its graph's `OpenOptions`), else this
    /// process's ([`Upgrade::for_this_process`]). So a linked host's call
    /// that refuses never upgrades a store through any path it takes,
    /// whatever the process would do.
    pub fn in_force() -> Self {
        UPGRADE_IN_SCOPE
            .with(std::cell::Cell::get)
            .unwrap_or_else(Self::for_this_process)
    }

    /// Whether this policy refuses an upgrade of a store that is
    /// `managed` or not ([`crate::managed::store_managed`]).
    fn refuses(self, managed: bool) -> bool {
        self.refusal(managed, String::new(), String::new())
            .is_some()
    }

    /// The refusal of an upgrade from `from` to `to` under this policy,
    /// of a store that is `managed` or not, `None` when it allows it:
    /// [`StoreError::UpgradeHeld`] only for [`Upgrade::Held`], and
    /// [`StoreError::UpgradeManaged`] only for a managed store under
    /// [`Upgrade::Standalone`], the cause the policy carried here.
    pub(crate) fn refusal(self, managed: bool, from: String, to: String) -> Option<StoreError> {
        match self {
            Upgrade::Allow => None,
            Upgrade::Standalone if !managed => None,
            Upgrade::Standalone => Some(StoreError::UpgradeManaged { from, to }),
            Upgrade::Refuse => Some(StoreError::UpgradeRefused { from, to }),
            Upgrade::Held => Some(StoreError::UpgradeHeld { from, to }),
        }
    }
}

/// What [`Store::execute_then`] did.
#[derive(Debug)]
pub struct Chained {
    pub first: Outcome,
    pub second: Option<Outcome>,
    /// Both were recorded; false when the second was refused, or the
    /// check before commit refused ([`Chained::checked`]), which left
    /// nothing recorded.
    pub recorded: bool,
    /// False when the check run before the transaction commits (a
    /// [`BeforeCommit`], such as a node's settle) refused it.
    pub checked: bool,
}

/// What [`Store::execute_chain`] did: every outcome, in order.
#[derive(Debug)]
pub struct ChainOutcomes {
    pub outcomes: Vec<Outcome>,
    /// All were recorded; false when a later one was refused, or the
    /// check before commit refused, which left nothing recorded.
    pub recorded: bool,
    /// False when the check before commit refused.
    pub checked: bool,
}

/// A check run inside a write transaction once every command in it has
/// run, before the transaction commits, over the same connection.
/// Settlement uses this check to evaluate the gate and append
/// `ledger.settle`. `Ok(false)` refuses: the transaction rolls back and nothing is
/// recorded; an error rolls it back too.
pub type BeforeCommit<'h> = &'h mut dyn FnMut(&Connection) -> Result<bool, StoreError>;

#[derive(Debug)]
pub struct Store {
    pub(crate) conn: Connection,
    /// Device/inode checked around SQLite's open. No independent descriptor:
    /// closing one could release this process's SQLite POSIX locks.
    file: Option<(u64, u64)>,
    pub(crate) ttl: Ms,
    /// The copy this open took before upgrading the store, if it did.
    backup: Option<PathBuf>,
    /// Whether that copy settled for a plain fsync ([`PLAIN_FSYNC_ENV`]).
    backup_weak: bool,
    /// Whether this open created the store and settled for a plain fsync
    /// there ([`PLAIN_FSYNC_ENV`]).
    created_weak: bool,
    /// How long an acked `purge_on_ack` body is kept
    /// ([`Store::set_ack_grace_days`]); 0 purges it at the ack.
    pub(crate) ack_grace_ms: u64,
    /// Mail reads write nothing ([`Store::set_pure_reads`]): always for a
    /// store opened read-only.
    pub(crate) pure_reads: bool,
    /// The wall clock a role check reads once its transaction holds the
    /// lock ([`Store::set_role_clock`]), so a write that waited past a
    /// `role:` lease's deadline is refused.
    pub(crate) role_clock: fn() -> u64,
    /// The interface's cancel for the call writing through this store
    /// ([`Store::set_cancel`]): an ack checks it under its write lock,
    /// before its commit, and a cancelled one writes nothing.
    pub(crate) cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Rings the watchers once the close left the store idle: after
    /// `conn`, so it drops after the connection's close.
    _closed: crate::idle_look::CloseRing,
}

/// Whether `command` may show a waiter mail: only by giving an actor a
/// role (whose mailbox it then reads), as a claim of a role or a
/// reconciled lease may. A heartbeat only extends a lease still live (one
/// past its deadline is refused), so its holder already read the role. A
/// command that can't is rung to the watchers only
/// ([`crate::wake::attribute`]); any other rings everyone, as does a
/// command this list doesn't name.
fn may_show_mail(command: &Command) -> bool {
    match command {
        Command::Claim { scope, .. } => scope.as_str().starts_with("role:"),
        // Losing a role or a lease only hides mail.
        Command::Heartbeat { .. }
        | Command::Register { .. }
        | Command::Release { .. }
        | Command::Expire { .. }
        | Command::ExpireDue { .. }
        | Command::Commit { .. }
        | Command::ObserveMain { .. }
        | Command::Abandon { .. }
        | Command::PruneRequests { .. }
        | Command::IssueAlias { .. }
        | Command::SetWork { .. } => false,
        #[allow(unreachable_patterns)]
        _ => true,
    }
}

fn journal_seq(tx: &Connection) -> Result<i64, StoreError> {
    Ok(
        tx.query_row("SELECT COALESCE(MAX(seq), 0) FROM journal", [], |r| {
            r.get(0)
        })?,
    )
}

/// Refuses a store another build has moved to a different schema since
/// this handle opened it: checked inside every transaction, so a process
/// that opened before an upgrade can't write a state that drops new fields.
pub(crate) fn check_schema(conn: &Connection) -> Result<(), StoreError> {
    let version: String =
        conn.query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })?;
    if version == SCHEMA_VERSION {
        Ok(())
    } else {
        Err(schema_error("schema", &version, SCHEMA_VERSION))
    }
}

/// The same for the mail tables' own version, which mail transactions also
/// check, so a process that opened before a mail upgrade writes nothing.
pub(crate) fn check_mail_schema(conn: &Connection) -> Result<(), StoreError> {
    check_schema(conn)?;
    let version: String =
        conn.query_row("SELECT value FROM meta WHERE key = 'msg_schema'", [], |r| {
            r.get(0)
        })?;
    if version == crate::mail::MAIL_SCHEMA_VERSION {
        Ok(())
    } else {
        Err(schema_error(
            "msg_schema",
            &version,
            crate::mail::MAIL_SCHEMA_VERSION,
        ))
    }
}

/// This build's versions as a label (`2+msg3`).
pub fn build_label() -> String {
    label(SCHEMA_VERSION, Some(crate::mail::MAIL_SCHEMA_VERSION))
}

/// A store's versions as a label: the schema, and the mail tables' own
/// version when they exist (`2+msg3`).
fn label(schema: &str, mail: Option<&str>) -> String {
    match mail {
        Some(m) => format!("{schema}+msg{m}"),
        None => schema.to_string(),
    }
}

/// Reads one `meta` value, if the table and the key exist.
pub(crate) fn meta(conn: &Connection, key: &str) -> Result<Option<String>, StoreError> {
    let has_meta = conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'")?
        .exists([])?;
    if !has_meta {
        return Ok(None);
    }
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()?)
}

type TableColumns = std::collections::BTreeMap<String, (String, bool, i64)>;

/// One column as the structure check compares it: its name, its type in
/// upper case, whether it's NOT NULL, and its place in the primary key (0
/// when it's in none), as `pragma_table_info` gives them.
pub(crate) type Column = (&'static str, &'static str, bool, i64);

/// Each table the structure check knows, with its columns (by name) as this
/// build creates them: the definitions in `SCHEMA`, the mail schema and the
/// ledger schema. Written out, not built from those definitions at each
/// check, which took an in-memory database and about 1.5 ms a process;
/// `the_reference_columns_are_the_schema_s` holds them to the definitions.
const REFERENCE_COLUMNS: &[(&str, &[Column])] = &[
    (
        "entries",
        &[
            ("blocking", "INTEGER", true, 0),
            ("data", "TEXT", true, 0),
            ("entry_id", "TEXT", true, 2),
            ("kind", "TEXT", true, 0),
            ("node_uuid", "TEXT", true, 1),
            ("opened_ms", "INTEGER", true, 0),
            ("severity", "TEXT", false, 0),
            ("slot", "TEXT", false, 0),
            ("state", "TEXT", true, 0),
            ("text", "TEXT", false, 0),
            ("title", "TEXT", true, 0),
            ("updated_ms", "INTEGER", true, 0),
        ],
    ),
    (
        "entry_events",
        &[
            ("actor", "TEXT", true, 0),
            ("at_ms", "INTEGER", true, 0),
            ("entry_id", "TEXT", true, 0),
            ("from_state", "TEXT", false, 0),
            ("log_seq", "INTEGER", false, 0),
            ("message_id", "TEXT", false, 0),
            ("node_uuid", "TEXT", true, 0),
            ("note", "TEXT", false, 0),
            ("op", "TEXT", true, 0),
            ("seq", "INTEGER", false, 1),
            ("sha", "TEXT", false, 0),
            ("to_state", "TEXT", true, 0),
            ("turn_id", "TEXT", false, 0),
        ],
    ),
    (
        "events",
        &[
            ("event", "TEXT", true, 0),
            ("id", "INTEGER", false, 1),
            ("seq", "INTEGER", true, 0),
        ],
    ),
    (
        "journal",
        &[
            ("command", "TEXT", true, 0),
            ("outcome", "TEXT", true, 0),
            ("seq", "INTEGER", false, 1),
        ],
    ),
    (
        "log",
        &[
            ("hash", "TEXT", true, 0),
            ("record", "TEXT", true, 0),
            ("seq", "INTEGER", false, 1),
        ],
    ),
    (
        "meta",
        &[("key", "TEXT", false, 1), ("value", "TEXT", true, 0)],
    ),
    (
        "msg_bodies",
        &[("parts", "TEXT", true, 0), ("seq", "INTEGER", false, 1)],
    ),
    (
        "msg_decisions",
        &[
            ("provenance", "TEXT", true, 0),
            ("seq", "INTEGER", false, 1),
        ],
    ),
    (
        "msg_deferred",
        &[
            ("due_ms", "INTEGER", true, 0),
            ("mailbox", "TEXT", true, 2),
            ("outcome", "TEXT", true, 0),
            ("seq", "INTEGER", true, 1),
            ("via", "TEXT", true, 0),
        ],
    ),
    (
        "msg_deliveries",
        &[
            ("acked_by", "TEXT", false, 0),
            ("acked_ms", "INTEGER", false, 0),
            ("acked_via", "TEXT", false, 0),
            ("mailbox", "TEXT", true, 2),
            ("outcome", "TEXT", false, 0),
            ("seq", "INTEGER", true, 1),
            ("shown_ms", "INTEGER", false, 0),
            ("state", "TEXT", true, 0),
        ],
    ),
    (
        "msg_links",
        &[
            ("entry", "TEXT", true, 3),
            ("node_id", "TEXT", true, 0),
            ("node_uuid", "TEXT", true, 2),
            ("seq", "INTEGER", true, 1),
        ],
    ),
    (
        "msg_members",
        &[
            ("added_by", "TEXT", true, 0),
            ("added_ms", "INTEGER", true, 0),
            ("mailbox", "TEXT", true, 2),
            ("room", "TEXT", true, 1),
        ],
    ),
    (
        "msg_messages",
        &[
            ("context_id", "TEXT", true, 0),
            ("digest", "TEXT", true, 0),
            ("kind", "TEXT", true, 0),
            ("message_id", "TEXT", true, 0),
            ("purge_after_ms", "INTEGER", false, 0),
            ("reference_ids", "TEXT", true, 0),
            ("request_digest", "TEXT", true, 0),
            ("retention", "TEXT", true, 0),
            ("room", "TEXT", false, 0),
            ("sender", "TEXT", true, 0),
            ("sent_ms", "INTEGER", true, 0),
            ("seq", "INTEGER", false, 1),
            ("size", "INTEGER", true, 0),
            ("via", "TEXT", false, 0),
        ],
    ),
    (
        "msg_meta",
        &[
            ("expires_ms", "INTEGER", false, 0),
            ("hold_ms", "INTEGER", false, 0),
            ("notified_ms", "INTEGER", false, 0),
            ("seq", "INTEGER", false, 1),
            ("slot", "TEXT", false, 0),
            ("slot_node", "TEXT", false, 0),
            ("supersedes", "TEXT", false, 0),
        ],
    ),
    (
        "msg_rooms",
        &[
            ("created_by", "TEXT", true, 0),
            ("created_ms", "INTEGER", true, 0),
            ("name", "TEXT", false, 1),
        ],
    ),
    (
        "state",
        &[
            ("coordinator", "TEXT", true, 0),
            ("id", "INTEGER", false, 1),
            ("seq", "INTEGER", true, 0),
        ],
    ),
];

fn table_columns(conn: &Connection, table: &str) -> Result<TableColumns, StoreError> {
    Ok(conn
        .prepare("SELECT name, upper(type), \"notnull\", pk FROM pragma_table_info(?1)")?
        .query_map([table], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The columns this build creates `table` with, when the check knows it.
fn reference_columns(table: &str) -> Option<&'static [Column]> {
    REFERENCE_COLUMNS
        .iter()
        .find(|(name, _)| *name == table)
        .map(|(_, columns)| *columns)
        .or_else(|| schema::reference_columns(table))
}

/// Each table's columns, from the creation definitions run in memory:
/// what [`REFERENCE_COLUMNS`] must match.
#[cfg(test)]
fn build_reference_columns() -> Result<std::collections::BTreeMap<String, TableColumns>, StoreError>
{
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(SCHEMA)?;
    reference.execute_batch(crate::mail::MAIL_SCHEMA)?;
    reference.execute_batch(crate::ledger::LEDGER_SCHEMA)?;
    crate::session::create_schema_9(&reference)?;
    crate::session::create_schema_10(&reference)?;
    let tables: Vec<String> = reference
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tables
        .into_iter()
        .map(|table| {
            let columns = table_columns(&reference, &table)?;
            Ok((table, columns))
        })
        .collect()
}

/// Require the recorded version's structure, and validate later known objects
/// if present: the upgrade will reuse them instead of replacing their shape.
pub(crate) fn check_coordinator_structure(
    conn: &Connection,
    schema: &str,
) -> Result<(), StoreError> {
    let mail = meta(conn, "msg_schema")?;
    let mail = match mail.as_deref() {
        None => 0,
        Some(version)
            if version == crate::mail::MAIL_SCHEMA_VERSION
                || crate::mail::UPGRADES_FROM.contains(&version) =>
        {
            version.parse::<u8>().map_err(|_| {
                schema_error("msg_schema", version, crate::mail::MAIL_SCHEMA_VERSION)
            })?
        }
        Some(version) => {
            return Err(schema_error(
                "msg_schema",
                version,
                crate::mail::MAIL_SCHEMA_VERSION,
            ));
        }
    };
    for (table, required_table) in schema::coordinator_tables(schema, mail) {
        let kind: Option<String> = conn
            .query_row(
                "SELECT type FROM sqlite_master WHERE name=?1",
                [table],
                |row| row.get(0),
            )
            .optional()?;
        if kind.is_none() && !required_table {
            continue;
        }
        if kind.as_deref() != Some("table") {
            return Err(StoreError::BadMeta(format!(
                "schema {schema}: missing table {table}"
            )));
        }
        // A table the reference doesn't define requires no columns.
        let Some(required) = reference_columns(table) else {
            continue;
        };
        let actual = table_columns(conn, table)?;
        for &(column, kind, not_null, pk) in required {
            let required_column = match (table, column) {
                ("msg_messages", "request_digest") => mail >= 2,
                ("msg_deliveries", "acked_via") => mail >= 3,
                ("msg_deliveries", "shown_ms") => mail >= 4,
                _ => true,
            };
            if !actual.contains_key(column) && !required_column {
                continue;
            }
            let same = actual
                .get(column)
                .is_some_and(|(k, n, p)| k == kind && *n == not_null && *p == pk);
            if !same {
                return Err(StoreError::BadMeta(format!(
                    "schema {schema}: incompatible column {table}.{column}"
                )));
            }
        }
    }
    Ok(())
}

/// Only an empty database may acquire a coordinator schema. Existing objects
/// must already name a supported coordinator version before any DDL or journal
/// mode change, and again inside the initialization/upgrade write transaction.
fn check_initializable(conn: &Connection) -> Result<(), StoreError> {
    if let Some(schema) = meta(conn, "schema")? {
        return if schema == SCHEMA_VERSION || UPGRADES_FROM.contains(&schema.as_str()) {
            check_coordinator_structure(conn, &schema)
        } else {
            Err(schema_error("schema", &schema, SCHEMA_VERSION))
        };
    }
    if conn.prepare("SELECT 1 FROM sqlite_master")?.exists([])? {
        return Err(StoreError::BadMeta(
            "schema (missing in a nonempty database)".into(),
        ));
    }
    Ok(())
}

/// The upgrade opening this store makes, as `(from, to)` labels: none for a
/// new store, one at this build's versions, or one no build here reads.
pub(super) fn upgrade_of(conn: &Connection) -> Result<Option<(String, String)>, StoreError> {
    check_initializable(conn)?;
    let Some(schema) = meta(conn, "schema")? else {
        return Ok(None);
    };
    let mail = meta(conn, "msg_schema")?;
    let main_up = UPGRADES_FROM.contains(&schema.as_str());
    // No mail tables yet, or a version the mail upgrade moves on.
    let mail_up = match mail.as_deref() {
        None => true,
        Some(m) => crate::mail::UPGRADES_FROM.contains(&m),
    };
    if !(main_up || (schema == SCHEMA_VERSION && mail_up)) {
        return Ok(None);
    }
    Ok(Some((
        label(&schema, mail.as_deref()),
        label(SCHEMA_VERSION, Some(crate::mail::MAIL_SCHEMA_VERSION)),
    )))
}

use strict_read::probe_upgrade;
pub use strict_read::{check_on_open, stored_label};

/// The database file at `path` says it's in WAL mode: its header's read
/// and write versions (bytes 18 and 19) are both 2. Read from the file, not
/// through SQLite, so nothing about it changes. Any failure reads as not.
fn in_wal_mode(path: &Path) -> bool {
    let mut header = [0u8; 20];
    crate::snapshot::read_header(path, &mut header)
        .is_ok_and(|()| header[18] == 2 && header[19] == 2)
}

/// How old a recovery copy left behind (by a process killed while it
/// made or read one) is before the next recovery removes it. A recovery
/// copy lives for the few seconds its probe takes.
pub(crate) const STALE_RECOVERY_COPY: Duration = Duration::from_secs(600);

/// The files SQLite keeps beside a database: copied with it where they
/// exist (the journal or the log to recover), and removed with it.
pub(crate) const RECOVERY_SIDES: [&str; 3] = ["-journal", "-wal", "-shm"];

/// The name a recovery copy of the store named `name` starts with.
fn recovery_prefix(name: &str) -> String {
    format!("{name}.recover-")
}

/// A recovery copy and its side files, removed on drop.
pub(crate) struct RecoveryCopy(pub(crate) PathBuf);

impl Drop for RecoveryCopy {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
        for end in RECOVERY_SIDES {
            std::fs::remove_file(side_path(&self.0, end)).ok();
        }
    }
}

/// Byte-for-byte recovery copy of `path` (plus `-journal`/`-wal`, never
/// `-shm`) beside it under [`crate::snapshot::with_source_gate`] (`0o600`).
///
/// A `-wal` is copied only beside a copy whose header is in WAL mode. A
/// `-wal` or `-shm` beside a store whose copied header isn't is refused
/// ([`StoreError::StrayWalPair`]), the copy removed: the probe refuses it
/// first, and this is its defence in depth, by `lstat` alone, with no
/// lock taken and nothing written.
pub(crate) fn copy_for_recovery(path: &Path) -> Result<RecoveryCopy, StoreError> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    remove_stale_recovery_copies(dir, &name);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let copy = RecoveryCopy(dir.join(format!("{}{pid}-{nanos}.sqlite", recovery_prefix(&name))));
    copy_new(path, &copy.0)?;
    injected("recovery_copy")?;
    // The copy's header, not the live one: it is what the copy opens as.
    // Unreadable reads as not WAL, so a side file beside it is refused.
    let wal = in_wal_mode(&copy.0);
    if !wal && wal_side_present(path)? {
        return Err(StoreError::StrayWalPair);
    }
    let sides: &[&str] = if wal {
        &["-journal", "-wal"]
    } else {
        &["-journal"]
    };
    for &end in sides {
        match copy_new(&side_path(path, end), &side_path(&copy.0, end)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(copy)
}

/// [`probe_upgrade`]'s answer for a store needing crash recovery, read from a copy.
fn probe_recovered_copy(path: &Path) -> Result<Option<(String, String)>, StoreError> {
    let copy = copy_for_recovery(path)?;
    let probe = open_durable(
        &copy.0,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    upgrade_of(&probe)
}

/// Copies `from` to `to`, a file that must not exist yet (never through
/// a link or over another file), readable by the owner only.
fn copy_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    crate::snapshot::with_source_gate(from, || {
        let mut source = File::open(from)?;
        let mut target = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(to)?;
        std::io::copy(&mut source, &mut target)?;
        Ok(())
    })?
}

/// Whether a name's part after [`recovery_prefix`] is one a recovery copy
/// takes: `<pid>-<nanos>.sqlite`, or that with one of
/// [`RECOVERY_SIDES`]. Only such files are ever removed as stale; a file
/// someone else named with the same prefix is left alone.
fn is_recovery_copy_rest(rest: &str) -> bool {
    let base = RECOVERY_SIDES
        .iter()
        .find_map(|end| rest.strip_suffix(end))
        .unwrap_or(rest);
    let Some(stem) = base.strip_suffix(".sqlite") else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    stem.split_once('-')
        .is_some_and(|(pid, nanos)| digits(pid) && digits(nanos))
}

/// Removes the recovery copies of the store named `name` in `dir` (and
/// their side files) that a killed process left more than
/// [`STALE_RECOVERY_COPY`] ago. Best effort: a copy that can't be read or
/// removed is left for the next recovery.
fn remove_stale_recovery_copies(dir: &Path, name: &str) {
    let prefix = recovery_prefix(name);
    scan_recovery_dir(dir, |entry| {
        let name = entry.file_name();
        let file = name.to_string_lossy();
        if file
            .strip_prefix(&prefix)
            .is_some_and(is_recovery_copy_rest)
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE_RECOVERY_COPY)
        {
            std::fs::remove_file(entry.path()).ok();
        }
    });
}

pub(crate) fn scan_recovery_dir(dir: &Path, visit: impl FnMut(std::fs::DirEntry)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    entries.flatten().for_each(visit);
}

#[cfg(test)]
thread_local! {
    /// How many times [`probe_upgrade`] ran on this thread, for the tests
    /// of the open that skips it ([`Store::open_checked`]).
    static PROBES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// What opening a graph finds in its store at `path` ([`check_on_open`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCheck {
    /// [`stored_label`]'s label.
    pub label: Option<String>,
    /// The upgrade opening the store for writing would make; a store this
    /// build doesn't read is refused instead.
    pub upgrade: Option<(String, String)>,
    /// The file found current: every check passed and no upgrade is
    /// needed. [`Store::open_checked`] takes it to skip its own first
    /// upgrade check while the store is still that file. `None` for a
    /// store that needs an upgrade, has no schema or doesn't exist, and
    /// where file identity isn't known.
    pub checked: Option<CheckedStore>,
}

/// A store file [`check_on_open`] found current, by its identity (device
/// and inode) when the check began; see [`Store::open_checked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedStore((u64, u64));

/// What a reader checks in a store that needs no upgrade, the same for
/// [`check_on_open`] and [`Store::open_read_only`]: the mail tables at
/// this build's version, and the store's ttl.
pub(super) fn current_ttl(conn: &Connection) -> Result<Ms, StoreError> {
    check_mail_schema(conn)?;
    let ttl: String =
        conn.query_row("SELECT value FROM meta WHERE key = 'ttl'", [], |r| r.get(0))?;
    ttl.parse()
        .map_err(|_| StoreError::BadMeta(format!("ttl {ttl}")))
}

/// Where the copies of the store at `path` go: beside it, as
/// `<name>.pre-<from>-to-<to>.sqlite`, with a number when that's taken.
fn backup_path(path: &Path, from: &str, to: &str) -> PathBuf {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut n = 1;
    loop {
        let candidate = if n == 1 {
            dir.join(format!("{name}.pre-{from}-to-{to}.sqlite"))
        } else {
            dir.join(format!("{name}.pre-{from}-to-{to}.{n}.sqlite"))
        };
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        n += 1;
    }
}

/// Opens a connection to a store, or a copy of one, that commits durably:
/// `synchronous=FULL`, so a commit reported done survives power loss, not
/// just a crash of the process (`NORMAL` in WAL mode can lose the last
/// commits), and on macOS `fullfsync`, since a plain fsync there leaves data
/// in the drive's cache. The coordinator writes rarely, so the cost is a few
/// ms a command. Set on every connection, read-only ones included, so no path
/// opens one with weaker settings.
pub(crate) fn open_durable(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    open_durable_wait(path, flags, BUSY_WAIT, None)
}

/// A missing/zero regular file is absent; an unreachable store link needs
/// repair, not initialization. Never let SQLite inspect a zero-page artifact:
/// its read-only pager may otherwise delete an existing WAL.
pub(crate) fn store_file_present(path: &Path) -> std::io::Result<bool> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            for ancestor in path.ancestors() {
                match std::fs::symlink_metadata(ancestor) {
                    Ok(metadata) if metadata.is_symlink() => {
                        if let Err(error) = std::fs::metadata(ancestor) {
                            return Err(std::io::Error::new(
                                error.kind(),
                                format!(
                                    "coordinator store has an unreachable link at {}; restore its target before retrying",
                                    ancestor.display()
                                ),
                            ));
                        }
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "coordinator store is not a regular file",
        ));
    }
    Ok(metadata.len() > 0)
}

fn open_durable_wait(
    path: &Path,
    flags: OpenFlags,
    wait: Duration,
    lock: Option<&crate::sqlite_header::HeaderConnection>,
) -> rusqlite::Result<Connection> {
    // Every open of a store file, or of a copy beside it, comes through
    // here: a routed checkout's is refused before SQLite sees it.
    crate::managed::sqlite_fence(path)?;
    // Every writable open of a store file, or of a copy beside it, comes
    // through here. A private temporary database (the empty path) holds
    // nothing of the store's.
    if !flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY)
        && !path.as_os_str().is_empty()
        && store_writes_forbidden()
    {
        return Err(writes_forbidden_error());
    }
    if flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        match store_file_present(path) {
            Ok(true) => {}
            Ok(false) => return Err(rusqlite::Error::InvalidPath(path.to_path_buf())),
            Err(error) => {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                    Some(error.to_string()),
                ));
            }
        }
    }
    // A strict read (writes forbidden) of a WAL store: both side files
    // must already be there, or SQLite would create them.
    let strict = flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY)
        && !path.as_os_str().is_empty()
        && store_writes_forbidden();
    if strict {
        strict_read::check_not_moved(lock, None)?;
    }
    // Held from before the check to the comparison below, so a WAL deleted
    // in between can't hand its inode to the one made after it.
    let held_wal = if strict { hold_wal(path) } else { None };
    let sides = if strict {
        strict_read_sides(path, lock)?
    } else {
        None
    };
    #[cfg(test)]
    if sides.is_some()
        && let Some(between) = BETWEEN_CHECK_AND_OPEN.with(|hook| hook.borrow_mut().take())
    {
        between();
    }
    let readonly_shm = sides.is_some() && process_forbids_store_writes();
    let wait = if flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        crate::idle_look::clamp_read_wait(wait)
    } else {
        wait
    };
    let opened = strict_read::open_checked(path, flags, readonly_shm, wait, sides.is_some(), lock);
    // Looked at again after the read: a side file made by anything in the
    // window (there now, and not the one the check found) is reported, not
    // undone (KM1b D3).
    if let Some(before) = &sides {
        strict_read::record_created_sides(path, before);
    }
    let conn = match (opened, &sides) {
        (Ok(conn), _) => conn,
        (Err(e), Some(_)) => {
            if !strict_read::is_moved(&e) {
                strict_read::wal_sides(path)?;
            }
            return Err(e);
        }
        (Err(e), None) => return Err(e),
    };
    drop(held_wal);
    // Every commit on a writable connection rings the store's waiters once
    // it is visible (the doorbell, `wake`).
    if !flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) && !path.as_os_str().is_empty() {
        crate::wake::install(&conn, path)?;
    }
    Ok(conn)
}

/// The outcome of a strict read with both WAL side files absent.
const READ_IDLE_WAL: &str =
    "the WAL coordinator is idle (both -wal and -shm are absent); no snapshot was read";
/// The marker a refused strict read puts before the missing file's name.
const READ_WOULD_CREATE: &str = "mdkg: a read-only open would create ";
/// The marker of a strict read refusing a `-wal` or `-shm` beside a store
/// in rollback mode, which `?` turns into [`StoreError::StrayWalPair`].
const STRAY_WAL_SIDE: &str = "mdkg: a -wal or -shm beside a store in rollback mode";

/// A side file of the store at `path` (`-wal` or `-shm`).
pub(crate) fn side_path(path: &Path, end: &str) -> PathBuf {
    let mut side = path.as_os_str().to_owned();
    side.push(end);
    PathBuf::from(side)
}

/// Whether a `-wal` or a `-shm` is beside the store at `path`, by `lstat`
/// alone: nothing is opened, created or locked. A look that fails for any
/// reason but absence is an error, since the check then can't say there is
/// none, and its caller refuses to open the store. SQLite
/// opens a store in WAL mode whenever a `-wal` is there, whatever its
/// header says, so a reader that finds one beside a rollback-mode header
/// must not open the store.
pub(crate) fn wal_side_present(path: &Path) -> std::io::Result<bool> {
    for end in ["-wal", "-shm"] {
        match std::fs::symlink_metadata(side_path(path, end)) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

#[cfg(test)]
thread_local! {
    /// Runs once on this thread between a strict read's check of the side
    /// files and its open, for the test of that window.
    static BETWEEN_CHECK_AND_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn on_between_check_and_open(hook: impl FnOnce() + 'static) {
    BETWEEN_CHECK_AND_OPEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

thread_local! {
    /// How many read-only opens ran on this thread
    /// ([`read_only_opens_on_this_thread`]).
    static READ_ONLY_OPENS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many read-only opens have run on this thread, for the tests that
/// count an operation's opens: a read that opens the store once, not
/// twice, is a test of the number. Each [`Store::open_read_only`] and
/// [`Store::with_read_only`] counts once, and a
/// [`Store::open_read_only_unless_idle`] that gives a handle or finds no
/// store.
#[doc(hidden)]
pub fn read_only_opens_on_this_thread() -> u64 {
    READ_ONLY_OPENS.with(std::cell::Cell::get)
}

pub(crate) fn count_read_only_open() {
    READ_ONLY_OPENS.with(|n| n.set(n.get() + 1));
}

/// What [`Store::open_read_only_unless_idle`] found at a store's path.
#[derive(Debug)]
pub enum ReadOnlyOpen {
    /// No store, or a file with no coordinator in it, as
    /// [`Store::open_read_only`]'s `None`.
    Absent,
    /// The store, opened for queries as [`Store::open_read_only`] opens it.
    Open(Box<Store>),
    /// A store with a current schema and no WAL side file (an idle WAL
    /// store, or one in rollback mode that a writer could switch to WAL
    /// once the check's lock is gone), checked and left closed: read it
    /// with [`Store::with_read_only`], which creates no side file.
    Idle,
}

pub use strict_read::{SideFileCreated, take_side_files_created};

pub(crate) fn durable_settings(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "fullfsync", true)?;
    conn.pragma_update(None, "checkpoint_fullfsync", true)?;
    Ok(())
}

/// How long a store connection waits for another process's lock.
const BUSY_WAIT: Duration = Duration::from_secs(30);

/// Polling status must fail promptly even when an exclusive locker prevents reads.
pub(crate) const READ_BUSY_WAIT: Duration = Duration::from_secs(5);

pub(super) fn read_only_error(error: StoreError) -> StoreError {
    match error {
        StoreError::Sqlite(error)
            if matches!(&error, rusqlite::Error::SqliteFailure(code, _)
                if matches!(code.extended_code, rusqlite::ffi::SQLITE_READONLY_RECOVERY | rusqlite::ffi::SQLITE_READONLY_ROLLBACK)) =>
        {
            StoreError::ReadRecoveryRequired(error)
        }
        other => other,
    }
}

/// Moves the store to WAL mode, if it isn't there already. SQLite never
/// waits on its busy handler for a journal-mode change, so a plain
/// `PRAGMA journal_mode = WAL` fails at once while another process holds
/// the store: the mode is read first (a read, which does wait), and only a
/// store not yet in WAL is switched, retrying a busy refusal for as long
/// as a write would wait.
fn to_wal(conn: &Connection) -> Result<(), StoreError> {
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if mode.eq_ignore_ascii_case("wal") {
        return Ok(());
    }
    let deadline = std::time::Instant::now() + BUSY_WAIT;
    loop {
        match conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// The documented override for file systems with no full sync barrier:
/// `MDKG_STORE_PLAIN_FSYNC=1` lets a backup copy settle for a plain
/// `fsync` where `F_FULLFSYNC` (or `fsync` itself) is refused as
/// unsupported. A plain macOS `fsync` can leave data in the drive's cache,
/// so this is a weaker guarantee, and an upgrade that relied on it records
/// it in the upgraded store (`meta.upgrade_barrier = "fsync"`) and says so.
pub const PLAIN_FSYNC_ENV: &str = "MDKG_STORE_PLAIN_FSYNC";

#[cfg(not(test))]
fn plain_fsync_allowed() -> bool {
    std::env::var_os(PLAIN_FSYNC_ENV).is_some_and(|v| v == "1")
}

#[cfg(test)]
thread_local! {
    static PLAIN_FSYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn plain_fsync_allowed() -> bool {
    PLAIN_FSYNC.with(std::cell::Cell::get)
}

/// Syncs a backup copy, or its folder, with the full barrier, refusing every
/// failure: a copy an upgrade relies on is durable or the upgrade doesn't
/// start. Where the full barrier isn't offered (`F_FULLFSYNC` on an SMB mount
/// answers ENOTSUP; some file systems answer EINVAL) it refuses, unless
/// [`PLAIN_FSYNC_ENV`] accepts a plain `fsync`. Returns whether it settled
/// for the plain one.
pub(crate) fn sync(file: &File, step: &'static str) -> std::io::Result<bool> {
    let unsupported = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
        ) || (cfg!(target_vendor = "apple") && e.raw_os_error() == Some(45))
    };
    match injected_io(step).and_then(|()| file.sync_all()) {
        Ok(()) => Ok(false),
        Err(e) if unsupported(&e) && plain_fsync_allowed() => {
            rustix::fs::fsync(file).map_err(std::io::Error::from)?;
            Ok(true)
        }
        Err(e) if unsupported(&e) => Err(std::io::Error::new(
            e.kind(),
            format!(
                "this file system offers no full sync barrier ({e}), so it can't be made \
                 durable; {PLAIN_FSYNC_ENV}=1 accepts a plain fsync, a weaker guarantee mdkg \
                 reports"
            ),
        )),
        Err(e) => Err(e),
    }
}

/// A store's own id, minted once and carried by its copies, so a copy
/// still matches the store after the repository moves.
fn mint_store_id(path: &Path) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seed = format!("{nanos}-{}-{}", std::process::id(), path.display());
    mdkg_format::Digest::of_bytes(seed.as_bytes()).hex()[..32].to_string()
}

/// Copies every page of `from` into `to` in one step, which writes `to` in
/// one transaction.
pub(crate) fn copy_all(from: &Connection, to: &mut Connection) -> Result<(), StoreError> {
    match Backup::new(from, to)?.step(-1)? {
        rusqlite::backup::StepResult::Done => Ok(()),
        other => Err(StoreError::Backup(format!("the copy stopped: {other:?}"))),
    }
}

/// An additive meta key: stores predating activity cursors start at zero.
/// Read without writing, so a receipt read cannot mutate the store.
pub(crate) fn restore_generation(conn: &Connection) -> Result<u64, StoreError> {
    meta(conn, "restore_generation")?
        .map(|v| {
            v.parse()
                .map_err(|_| StoreError::BadMeta(format!("restore_generation {v:?}")))
        })
        .transpose()
        .map(|v| v.unwrap_or(0))
}

/// Prepare a private SQLite temporary database, which SQLite deletes on close.
/// Stamp the next generation before importing any pages into the live store:
/// the restore's one backup transaction then lands content and generation
/// together, even if the process exits before post-copy tidying. The saved
/// backup remains untouched. A temporary database can spill pages to disk.
fn restore_image(source: &Connection, current: u64) -> Result<Connection, StoreError> {
    let mut image = open_durable(Path::new(""), OpenFlags::default())?;
    copy_all(source, &mut image)?;
    let next = current
        .max(restore_generation(&image)?)
        .checked_add(1)
        .ok_or_else(|| StoreError::Restore("restore generation is exhausted".into()))?;
    image.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('restore_generation', ?1)",
        [next.to_string()],
    )?;
    Ok(image)
}

#[cfg(test)]
thread_local! {
    /// A step at which this thread's next store open fails, for the
    /// upgrade's fault-injection tests.
    pub(crate) static FAIL_AT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
    static PAUSE_CREATION: std::cell::RefCell<Option<(&'static str, PathBuf)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn injected(step: &'static str) -> Result<(), StoreError> {
    PAUSE_CREATION.with(|hook| {
        if let Some((phase, ready)) = hook.borrow().as_ref()
            && *phase == step
        {
            std::fs::write(ready, b"ready").expect("creation checkpoint");
            loop {
                std::thread::park();
            }
        }
    });
    if FAIL_AT.with(|f| f.get()) == Some(step) {
        return Err(StoreError::Io(std::io::Error::other(format!(
            "injected failure at {step}"
        ))));
    }
    Ok(())
}

#[cfg(not(test))]
fn injected(_step: &'static str) -> Result<(), StoreError> {
    Ok(())
}

/// Makes the store's entry in its folder, and the folder's entry in its
/// parent (the folder may be new: `open_between` creates it),
/// durable. Returns whether a sync settled for a plain `fsync`.
fn sync_store_entries(dir: &Path) -> Result<bool, StoreError> {
    let mut weak = sync_entry(dir, "store_folder_sync")?;
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        weak |= sync_entry(parent, "store_parent_sync")?;
    }
    Ok(weak)
}

/// Syncs one folder with the full barrier, as [`sync`] does: where the file
/// system refuses it (an SMB mount's `F_FULLFSYNC`), only [`PLAIN_FSYNC_ENV`]
/// settles for a plain `fsync`, and says so. A test's injected failure
/// replaces the sync's own result, so a caller that dropped the result would
/// be caught.
fn sync_entry(dir: &Path, step: &'static str) -> Result<bool, StoreError> {
    Ok(File::open(dir).and_then(|folder| sync(&folder, step))?)
}

#[cfg(test)]
thread_local! {
    /// Every sync on this thread fails as unsupported (no full barrier
    /// anywhere), so a test can also inject a failure at another step.
    static NO_BARRIER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`injected`] for a sync: the step fails as a file system that offers
/// no full barrier would, with an unsupported error, so a test shows it
/// is refused, or, with the override, settled for a plain fsync.
#[cfg(test)]
pub(crate) fn injected_io(step: &'static str) -> std::io::Result<()> {
    if FAIL_AT.with(|f| f.get()) == Some(step) || NO_BARRIER.with(std::cell::Cell::get) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("injected unsupported sync at {step}"),
        ));
    }
    Ok(())
}

#[cfg(not(test))]
pub(crate) fn injected_io(_step: &'static str) -> std::io::Result<()> {
    Ok(())
}

/// Copies the store `conn` has open (at `path`, with no transaction of its
/// own open) with SQLite's backup API, syncs the copy and its folder, and
/// marks it with the store it came from. Written under a temporary name
/// of its own and published without replacing anything, so a copy that
/// exists is complete, and two copies taken at once (snapshots hold no
/// lock) each land whole under their own names.
fn back_up(conn: &Connection, path: &Path, from: &str, to: &str) -> Result<PathBuf, StoreError> {
    back_up_noting(conn, path, from, to).map(|(copy, _)| copy)
}

/// Syncs a copy's folder ([`sync`]), saying whether it settled for a plain
/// `fsync`.
fn sync_folder(dir: &Path, step: &'static str) -> Result<bool, StoreError> {
    File::open(dir)
        .and_then(|d| sync(&d, step))
        .map_err(|e| StoreError::Backup(format!("can't sync the copy's folder: {e}")))
}

/// The proof beside a copy (`<copy>.synced`) that its final folder
/// barrier held: the copy's own generation (a random id written into its
/// `meta.backup_generation` before it was published), with its
/// inode, length and modification time, so a proof never vouches for
/// another file under the same name, a replacement on a file system that
/// reuses inodes included. Device numbers change across reboots/remounts and
/// are not durable identity. A proof goes whenever its copy does
/// ([`remove_copy`]).
fn proof_path(copy: &Path) -> PathBuf {
    side_path(copy, ".synced")
}

/// Removes a copy and, in the same step, its proof.
pub(crate) fn remove_copy(copy: &Path) {
    std::fs::remove_file(copy).ok();
    std::fs::remove_file(proof_path(copy)).ok();
}

fn proof_of(copy: &Path, generation: &str) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(copy)?;
    if !m.is_file() {
        return Err(std::io::Error::other("a copy is a file"));
    }
    Ok(format!(
        "mdkg-copy-synced gen={generation} ino={} len={} mtime={}.{}\n",
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ))
}

fn proof_matches(found: &str, expected: &str) -> bool {
    if found == expected {
        return true;
    }
    // Old proofs persisted the device as well. Ignore only that decimal
    // field; every stable field, including generation and inode, must match.
    let Some((prefix, rest)) = found.split_once(" dev=") else {
        return false;
    };
    let Some((device, suffix)) = rest.split_once(' ') else {
        return false;
    };
    !device.is_empty()
        && device.bytes().all(|b| b.is_ascii_digit())
        && device.parse::<u64>().is_ok()
        && format!("{prefix} {suffix}") == expected
}

/// Writes `copy`'s proof, new (never through a link or over another
/// file), synced, with its folder.
fn write_proof(copy: &Path, generation: &str) -> Result<(), StoreError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let text = proof_of(copy, generation)?;
    let proof = proof_path(copy);
    // A proof left by an earlier copy of this name can't vouch for this
    // one (another generation): it goes, so this copy isn't left weak.
    if std::fs::symlink_metadata(&proof).is_ok() {
        std::fs::remove_file(&proof)?;
    }
    let written = (|| -> Result<(), StoreError> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&proof)?;
        file.write_all(text.as_bytes())?;
        let dir = proof.parent().unwrap_or(Path::new("."));
        if sync(&file, "proof_sync")? || sync_folder(dir, "proof_folder")? {
            return Err(StoreError::Backup(
                "the proof settled for a plain fsync".into(),
            ));
        }
        Ok(())
    })();
    if written.is_err() {
        std::fs::remove_file(&proof).ok();
    }
    written
}

/// A copy's barrier as its readers take it: its own `backup_barrier`
/// mark, lifted only by a proof that matches the copy and its generation
/// ([`write_proof`]). A copy from before proofs, with no mark, reads as
/// it always did.
fn copy_barrier(copy: &Path, marked: Option<String>, generation: Option<&str>) -> Option<String> {
    let proven = || {
        let Some(generation) = generation.filter(|g| !g.is_empty()) else {
            return false;
        };
        let Ok(meta) = std::fs::symlink_metadata(proof_path(copy)) else {
            return false;
        };
        meta.is_file()
            && meta.len() < 512
            && std::fs::read_to_string(proof_path(copy))
                .ok()
                .zip(proof_of(copy, generation).ok())
                .is_some_and(|(found, want)| proof_matches(&found, &want))
    };
    match marked {
        Some(m) if m == "fsync" && proven() => None,
        m => m,
    }
}

/// [`back_up`], saying whether a sync settled for a plain `fsync`
/// ([`PLAIN_FSYNC_ENV`]).
fn back_up_noting(
    conn: &Connection,
    path: &Path,
    from: &str,
    to: &str,
) -> Result<(PathBuf, bool), StoreError> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    crate::managed::fence(path)?;
    may_write()?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let fail = |e: &dyn fmt::Display| StoreError::Backup(e.to_string());
    let of = std::fs::canonicalize(path).map_err(|e| fail(&e))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let partial = backup_path(path, from, to).with_extension(format!(
        "sqlite.partial-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    // SQLite's NOFOLLOW checks every component. Resolve only the parent.
    let dir = partial.with_file_name(".");
    let dir = dir.canonicalize().map_err(|e| fail(&e))?;
    let partial = dir.join(partial.file_name().unwrap_or_default());
    let seed = format!("{}-{}", mdkg_format::Uuid7::now(), partial.display());
    let generation = mdkg_format::Digest::of_bytes(seed.as_bytes()).hex()[..32].to_string();
    let mut weak = false;
    // Start cleanup only after exclusive creation succeeds.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&partial)
        .map_err(|e| fail(&e))?;
    let result = (|| -> Result<PathBuf, StoreError> {
        // Restore any owner bits the umask removed before SQLite opens the file.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut copy = open_durable(&partial, flags)?;
        copy_all(conn, &mut copy)?;
        injected("copy_open")?;
        // Clear the copied WAL mode so readers need no side files.
        let _: String = copy.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
        copy.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('backup_of', ?1)",
            [of.to_string_lossy()],
        )?;
        // Always mark this generation weak. Only its own proof, written
        // after the final folder barrier, can lift the mark (see `copy_barrier`).
        copy.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('backup_barrier', 'fsync')",
            [],
        )?;
        copy.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('backup_generation', ?1)",
            [&generation],
        )?;
        copy.close().map_err(|(_, e)| e)?;
        weak |= sync(&file, "copy_sync")?;
        drop(file);
        weak |= sync_folder(&dir, "copy_folder_barrier")?;
        // Publish under the first free name without replacing another copy.
        let target = loop {
            let target = backup_path(path, from, to);
            match std::fs::hard_link(&partial, &target) {
                Ok(()) => break target,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        };
        std::fs::remove_file(&partial).ok();
        // Remove the copy if its name and the partial's removal can't be
        // made durable. A crash that restores it leaves it marked weak.
        let synced =
            injected("copy_folder_sync").and_then(|()| sync_folder(&dir, "copy_folder_published"));
        match synced {
            Ok(later_weak) => weak |= later_weak,
            Err(e) => {
                remove_copy(&target);
                return Err(e);
            }
        }
        // Every barrier held: the proof beside it lifts the mark. A proof
        // that can't be written leaves the copy weak, never failed.
        if !weak && write_proof(&target, &generation).is_err() {
            weak = true;
        }
        Ok(target)
    })();
    if result.is_err() {
        std::fs::remove_file(&partial).ok();
    }
    result.map(|copy| (copy, weak)).map_err(|e| fail(&e))
}

/// Copies the store at `path` beside it, as an upgrade does, named
/// `<name>.pre-<its versions>-to-<label>.sqlite` and marked as its copy,
/// so `store snapshots` lists it and `store restore` takes it (`migrate`
/// takes one before it changes anything).
pub fn snapshot(path: &Path, label: &str) -> Result<PathBuf, StoreError> {
    crate::managed::fence(path)?;
    may_write()?;
    let bad = |c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '+');
    if label.is_empty() || label.chars().any(bad) {
        return Err(StoreError::Backup(format!(
            "a snapshot label is letters, digits, -, _ and +, not {label:?}"
        )));
    }
    let reader = open_durable(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let from = label_of(&reader)?;
    back_up(&reader, path, &from, label)
}

/// A store's versions as a label, read from its `meta`.
fn label_of(conn: &Connection) -> Result<String, StoreError> {
    Ok(label(
        &meta(conn, "schema")?.unwrap_or_default(),
        meta(conn, "msg_schema")?.as_deref(),
    ))
}

/// A copy of a store, as `store snapshots` lists it.
#[derive(Debug, Clone)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub schema: Option<String>,
    pub msg_schema: Option<String>,
    /// The store it was copied from.
    pub backup_of: Option<String>,
    /// The store's own id, as the copy carries it.
    pub store_id: Option<String>,
    /// `fsync` when the copy was synced with a plain fsync only, under
    /// [`PLAIN_FSYNC_ENV`]: a weaker guarantee than the full barrier.
    pub barrier: Option<String>,
    pub bytes: u64,
    pub modified_ms: u64,
}

/// Whether a copy (marked `backup_of`, carrying `store_id`, at `copy`) is
/// one of the store at `path`: the same path, or, after the repository
/// moved, the same `store_id` with the copy beside the store (so a clone
/// made with `cp -a` doesn't take another clone's copies).
pub fn copy_of(path: &Path, copy: &Path, backup_of: Option<&str>, store_id: Option<&str>) -> bool {
    let Ok(of) = std::fs::canonicalize(path) else {
        return false;
    };
    if backup_of.is_some_and(|b| Path::new(b) == of) {
        return true;
    }
    let beside = std::fs::canonicalize(copy)
        .ok()
        .and_then(|c| c.parent().map(Path::to_path_buf))
        == of.parent().map(Path::to_path_buf);
    let ours = open_durable(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()
        .and_then(|c| meta(&c, "store_id").ok().flatten());
    beside && backup_of.is_some() && store_id.is_some() && store_id == ours.as_deref()
}

/// The copies taken of the store at `path`, oldest first.
pub fn backups(path: &Path) -> Result<Vec<BackupInfo>, StoreError> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = format!("{name}.pre-");
    let mut found = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let file = entry.file_name().to_string_lossy().into_owned();
        if !file.starts_with(&prefix) || !file.ends_with(".sqlite") {
            continue;
        }
        let meta_fs = std::fs::symlink_metadata(entry.path())?;
        if !meta_fs.is_file() {
            continue;
        }
        let read = open_durable(
            &entry.path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        );
        let value = |key: &str| read.as_ref().ok().and_then(|c| meta(c, key).ok().flatten());
        found.push(BackupInfo {
            path: entry.path(),
            schema: value("schema"),
            msg_schema: value("msg_schema"),
            backup_of: value("backup_of"),
            store_id: value("store_id"),
            barrier: copy_barrier(
                &entry.path(),
                value("backup_barrier"),
                value("backup_generation").as_deref(),
            ),
            bytes: meta_fs.len(),
            modified_ms: meta_fs
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or_default(),
        });
    }
    found.sort_by_key(|b| (b.modified_ms, b.path.clone()));
    Ok(found)
}

/// What a restore did.
#[derive(Debug, Clone)]
pub struct Restored {
    /// The copy restored.
    pub from: PathBuf,
    /// The store's versions before and after (labels like `2+msg3`).
    pub replaced: String,
    pub restored: String,
    /// A copy of the store as it was just before, so a restore can be
    /// undone the same way.
    pub previous: PathBuf,
    /// Whether that copy settled for a plain fsync ([`PLAIN_FSYNC_ENV`]).
    pub previous_weak: bool,
    /// `fsync` when the restored copy itself was synced that way.
    pub from_barrier: Option<String>,
}

/// Restores the store at `path` from `copy`, one of its own copies:
/// refused while any process has the store open, for a copy of another
/// store, and for one a newer build wrote. The store as it was is copied
/// first; the restore itself is one transaction, so it lands whole or not
/// at all, and leaves no WAL behind.
pub fn restore(path: &Path, copy: &Path) -> Result<Restored, StoreError> {
    restore_checked(path, copy, None, || {})
}

/// [`restore`], refused unless the store's record chain still ends at
/// `expected_head` once the restore holds its exclusive lock, so nothing
/// that landed after that record is thrown away (`migrate --rollback`
/// passes its import's last record). A refusal restores nothing and
/// leaves the store in WAL mode, as it was.
pub fn restore_if_head(
    path: &Path,
    copy: &Path,
    expected_head: &str,
) -> Result<Restored, StoreError> {
    restore_checked(path, copy, Some(expected_head), || {})
}

/// Read-only preflight validation of a backup `copy` against the live store at
/// `path`: checks SQLite integrity (`PRAGMA quick_check`), backup provenance
/// (`backup_of` + `store_id` via [`copy_of`]), and schema compatibility without
/// mutating either file.
pub fn check_restore_source(path: &Path, copy: &Path) -> Result<(), StoreError> {
    validate_restore_source(path, copy).map(|_| ())
}

fn validate_restore_source(
    path: &Path,
    copy: &Path,
) -> Result<(Connection, String, Option<String>, Option<String>), StoreError> {
    let refuse = |why: String| StoreError::Restore(why);
    let of = std::fs::canonicalize(path).map_err(|e| refuse(format!("{}: {e}", path.display())))?;
    let source = open_durable(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| refuse(format!("{} can't be read: {e}", copy.display())))?;
    let ok: String = source
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|e| refuse(format!("{} can't be read: {e}", copy.display())))?;
    if ok != "ok" {
        return Err(refuse(format!("{} is damaged: {ok}", copy.display())));
    }
    let theirs = meta(&source, "store_id")?;
    let from_barrier = copy_barrier(
        copy,
        meta(&source, "backup_barrier")?,
        meta(&source, "backup_generation")?.as_deref(),
    );
    match meta(&source, "backup_of")? {
        Some(b) if copy_of(path, copy, Some(&b), theirs.as_deref()) => {}
        Some(b) => {
            return Err(refuse(format!(
                "{} is a copy of {b}, not of this repository's store {}",
                copy.display(),
                of.display()
            )));
        }
        None => {
            return Err(refuse(format!(
                "{} isn't a copy mdkg took of a store",
                copy.display()
            )));
        }
    }
    let schema = meta(&source, "schema")?.unwrap_or_default();
    let mail = meta(&source, "msg_schema")?;
    if schema != SCHEMA_VERSION && !UPGRADES_FROM.contains(&schema.as_str()) {
        return Err(refuse(format!(
            "{} has schema {schema:?}, which this build doesn't read{}",
            copy.display(),
            match schema_error("schema", &schema, SCHEMA_VERSION) {
                StoreError::Schema(_) => " (a newer build wrote it)",
                _ => "",
            }
        )));
    }
    if let Some(m) = mail.as_deref()
        && !crate::mail::UPGRADES_FROM.contains(&m)
        && m != crate::mail::MAIL_SCHEMA_VERSION
    {
        return Err(refuse(format!(
            "{} has mail schema {m:?}, which this build doesn't read",
            copy.display()
        )));
    }
    Ok((source, schema, mail, from_barrier))
}

/// The restore, running `after_switch` once the store has left WAL mode
/// (tests use it to act at that moment).
fn restore_checked(
    path: &Path,
    copy: &Path,
    expected_head: Option<&str>,
    after_switch: impl FnOnce(),
) -> Result<Restored, StoreError> {
    crate::managed::fence(path)?;
    may_write()?;
    let refuse = |why: String| StoreError::Restore(why);
    let (source, schema, mail, from_barrier) = validate_restore_source(path, copy)?;

    let mut store = open_durable(path, OpenFlags::default())?;
    store.busy_timeout(Duration::ZERO)?;
    // Why the head no longer matches, if it doesn't.
    let head_moved = |conn: &Connection, expected: &str| -> Result<Option<String>, StoreError> {
        let has_log = conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'log'")?
            .exists([])?;
        let head = if has_log {
            crate::log::head(conn)?
        } else {
            None
        };
        if head.as_ref().map(|(_, h)| h.as_str()) == Some(expected) {
            return Ok(None);
        }
        Ok(Some(format!(
            "the store's head moved: its chain ends at {}, not {expected}, so restoring would \
             drop what landed since",
            head.map_or_else(|| "nothing".to_string(), |(s, h)| format!("seq {s} ({h})"))
        )))
    };
    // A moved head is refused before anything changes, under a write lock
    // (in whatever journal mode the store is in).
    let original: String = store.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    let original = match original.to_ascii_lowercase().as_str() {
        m @ ("wal" | "delete" | "truncate" | "persist") => m.to_string(),
        _ => "wal".to_string(),
    };
    if let Some(expected) = expected_head {
        store.execute_batch("BEGIN IMMEDIATE")?;
        let checked = head_moved(&store, expected);
        store.execute_batch("ROLLBACK")?;
        if let Some(why) = checked? {
            return Err(refuse(why));
        }
    }
    // Leaving WAL mode needs every other connection closed (an idle one
    // still holds the WAL index), and folds any WAL left behind into the
    // file: the test that nothing else has the store open.
    let mode: Result<String, _> = store.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0));
    match mode.as_deref() {
        Ok("delete") => {}
        Ok(other) => {
            return Err(refuse(format!(
                "another process has {} open (an mdkg command, the MCP server or the \
                 launcher): stop it first (it stayed in {other} mode)",
                path.display()
            )));
        }
        Err(e) => {
            return Err(refuse(format!(
                "another process may have {} open (an mdkg command, the MCP server or \
                 the launcher): stop it first ({e})",
                path.display()
            )));
        }
    }
    after_switch();
    // From here until the copy lands, any refusal or failure leaves the
    // store as it was but in rollback mode: each one puts the store's own
    // journal mode back, and says so if it can't (the store is valid
    // either way).
    let prepared = (|| -> Result<(String, PathBuf, bool), StoreError> {
        // Held until this connection closes: nothing opens it in between.
        store
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
            .map_err(|e| refuse(format!("couldn't lock {}: {e}", path.display())))?;
        // Checked again under the exclusive lock: a write may have landed
        // since.
        if let Some(expected) = expected_head
            && let Some(moved) = head_moved(&store, expected)?
        {
            return Err(refuse(moved));
        }
        let replaced = label(
            &meta(&store, "schema")?.unwrap_or_default(),
            meta(&store, "msg_schema")?.as_deref(),
        );
        let incoming = restore_image(&source, restore_generation(&store)?)?;
        let (previous, previous_weak) = back_up_noting(&store, path, &replaced, "restore")
            .map_err(|e| refuse(format!("the store couldn't be copied first: {e}")))?;
        if let Err(e) = injected("restore_write").and_then(|()| copy_all(&incoming, &mut store)) {
            // One transaction, but a failure while SQLite finishes it (a
            // failed sync after the journal is cleared) can leave the copy
            // landed: so the store as it was stays, and the error says so,
            // and how far that copy can be trusted.
            let weak = if previous_weak {
                " (synced with a plain fsync only: a power loss can lose it, so take a \
                 snapshot of whichever store you keep, without MDKG_STORE_PLAIN_FSYNC, once \
                 this is settled)"
            } else {
                ""
            };
            return Err(refuse(format!(
                "the copy failed ({e}), and may have landed in part or whole; the store as it \
                 was is at {}{weak}, which `store restore` puts back",
                previous.display()
            )));
        }
        Ok((replaced, previous, previous_weak))
    })();
    let (replaced, previous, previous_weak) = match prepared {
        Ok(done) => done,
        Err(e) => {
            // Through a fresh connection: in exclusive locking mode SQLite
            // reports the new mode at once but writes it only with the
            // next transaction, which never comes.
            drop(store);
            // And read back through another one: a switch SQLite can't
            // write (no room for its journal) can still report success.
            let back: Result<String, _> = open_durable(path, OpenFlags::default())
                .and_then(|c| {
                    c.busy_timeout(Duration::from_secs(5))?;
                    c.query_row(&format!("PRAGMA journal_mode = {original}"), [], |r| {
                        r.get::<_, String>(0)
                    })
                })
                .and_then(|_| {
                    open_durable(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?.query_row(
                        "PRAGMA journal_mode",
                        [],
                        |r| r.get(0),
                    )
                });
            return Err(match back {
                Ok(mode) if mode.eq_ignore_ascii_case(&original) => e,
                Ok(mode) => refuse(format!("{e}; and the store stayed in {mode} mode")),
                Err(why) => refuse(format!(
                    "{e}; and its journal mode couldn't be put back ({original}): {why}"
                )),
            });
        }
    };
    // Landed: what follows is tidying, which can't make it fail.
    let tidied = store
        .execute(
            "DELETE FROM meta WHERE key IN ('backup_of', 'backup_barrier', 'backup_generation')",
            [],
        )
        .is_ok();
    // Exclusive locking mode keeps the rollback journal (zeroed, so not
    // hot), with page images of the store as it was: removed while the
    // lock still keeps everyone else out.
    let journal = path.with_file_name(format!(
        "{}-journal",
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    // Never a journal SQLite still needs: if that delete failed, it may be
    // hot, for the next opener to roll back.
    if tidied {
        std::fs::remove_file(journal).ok();
    }
    store.close().map_err(|(_, e)| e)?;
    // The copy landed outside WAL mode, where no WAL hook runs: ring the
    // store's waiters by hand (the doorbell, `wake`).
    crate::wake::ring(path);
    Ok(Restored {
        from: copy.to_path_buf(),
        replaced,
        restored: label(&schema, mail.as_deref()),
        previous,
        previous_weak,
        from_barrier,
    })
}

/// A `key` version this build can't use: a newer one (`Schema`, which a
/// newer build reads), or a value no build wrote (`BadMeta`).
fn schema_error(key: &str, version: &str, ours: &str) -> StoreError {
    let newer = matches!(
        (version.parse::<u64>(), ours.parse::<u64>()),
        (Ok(v), Ok(ours)) if v > ours
    );
    match (newer, key) {
        (true, "schema") => StoreError::Schema(version.to_string()),
        (true, _) => StoreError::Schema(format!("msg {version}")),
        (false, _) => StoreError::BadMeta(format!("{key} {version:?}")),
    }
}

/// The coordinator state as `conn`'s transaction reads it: the lease
/// state an entry op's class is judged on.
pub(crate) fn coordinator_in(conn: &Connection) -> Result<Coordinator, StoreError> {
    Ok(load(conn, 0)?.1)
}

pub(crate) fn load(conn: &Connection, ttl: Ms) -> Result<(i64, Coordinator), StoreError> {
    check_schema(conn)?;
    let row: Option<(i64, String)> = conn
        .query_row("SELECT seq, coordinator FROM state WHERE id = 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let journal_seq = journal_seq(conn)?;
    let (state_seq, mut coordinator) = match row {
        Some((seq, json)) => (seq, serde_json::from_str::<Coordinator>(&json)?),
        None => (0, Coordinator::new(ttl)),
    };
    coordinator.upgrade_done_marks();
    if state_seq != journal_seq {
        return Err(StoreError::Inconsistent {
            state_seq,
            journal_seq,
        });
    }
    Ok((state_seq, coordinator))
}

impl Store {
    /// Records an already-read observation on a fresh, zero-wait connection.
    /// Never creates/upgrades/repairs a store, expires leases, or runs Git.
    /// `Some(reason)` means the observation was deferred without a write.
    pub fn try_record_observation(
        path: &Path,
        observation: &Observation,
    ) -> Result<Option<&'static str>, StoreError> {
        crate::managed::fence(path)?;
        may_write()?;
        let attempt = || -> Result<Option<&'static str>, StoreError> {
            let mut conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.busy_timeout(Duration::ZERO)?;
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
            durable_settings(&conn)?;
            conn.pragma_update(None, "wal_autocheckpoint", 0)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            check_mail_schema(&tx)?;
            let ttl: String =
                tx.query_row("SELECT value FROM meta WHERE key = 'ttl'", [], |r| r.get(0))?;
            let ttl = ttl.parse().map_err(|_| StoreError::BadMeta("ttl".into()))?;
            let (seq, mut state) = load(&tx, ttl)?;
            if state.generation() != observation.read_generation {
                return Ok(Some("coordinator changed"));
            }
            let before = state.clone();
            let command = Command::ObserveMain {
                observation: observation.clone(),
            };
            let outcome = state.apply(&command);
            if matches!(outcome, Outcome::Refused { .. }) {
                return Ok(Some("coordinator changed"));
            }
            if state == before {
                return Ok(None);
            }
            Self::save(&tx, seq + 1, &command, &outcome, &mut state)?;
            tx.commit()?;
            // This connection carries no hooks (they would checkpoint):
            // ring the store's waiters by hand (the doorbell, `wake`).
            crate::wake::ring(path);
            Ok(None)
        };
        match attempt() {
            Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(code, _)))
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                Ok(Some("store busy"))
            }
            Err(StoreError::Schema(_) | StoreError::BadMeta(_)) => Ok(Some("schema not current")),
            other => other,
        }
    }

    /// Whether `path` is still the file this store opened: false once it
    /// was replaced or removed, and where file identity isn't known.
    pub fn still_at(&self, path: &Path) -> bool {
        match (self.file, crate::activity::identity_at(path)) {
            (Some(opened), Ok(Some(now))) => opened == now,
            _ => false,
        }
    }

    /// Opens an existing coordinator for queries only. Never creates,
    /// upgrades, repairs, changes journal mode or checkpoints the store.
    /// A missing or zero-object store reads as absent. Hot journals require a
    /// writer and return `ReadRecoveryRequired`. Each lock wait is at most 5 s.
    /// SQLite may maintain its WAL-index cache files during a read.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>, StoreError> {
        Self::open_read_only_locked(path, None)
    }

    fn open_read_only_locked(
        path: &Path,
        lock: Option<&crate::sqlite_header::HeaderConnection>,
    ) -> Result<Option<Self>, StoreError> {
        count_read_only_open();
        match Self::read_only_uncounted(path, lock, false)? {
            ReadOnlyOpen::Open(store) => Ok(Some(*store)),
            ReadOnlyOpen::Absent | ReadOnlyOpen::Idle => Ok(None),
        }
    }

    /// [`Store::open_read_only`], except that a store with no `-wal` and no
    /// `-shm` (an idle WAL, or a rollback-mode store) is checked under the
    /// lock of [`crate::idle_look`] and left closed as
    /// [`ReadOnlyOpen::Idle`]: a handle on it would make SQLite create both
    /// side files, at once or after a writer switched it to WAL. Its
    /// reader reads it with [`Store::with_read_only`]. Every refusal of
    /// [`Store::open_read_only`] (a newer or older schema, a hot journal,
    /// a half pair) is the same. Only an open that gives a handle or finds
    /// no store counts as a read-only open
    /// ([`read_only_opens_on_this_thread`]).
    pub fn open_read_only_unless_idle(path: &Path) -> Result<ReadOnlyOpen, StoreError> {
        let opened = Self::read_only_uncounted(path, None, true);
        if !matches!(opened, Ok(ReadOnlyOpen::Idle)) {
            count_read_only_open();
        }
        opened
    }

    /// The read-only open, not counted: `idle` returns an idle WAL store
    /// as [`ReadOnlyOpen::Idle`] instead of opening it.
    fn read_only_uncounted(
        path: &Path,
        lock: Option<&crate::sqlite_header::HeaderConnection>,
        idle: bool,
    ) -> Result<ReadOnlyOpen, StoreError> {
        crate::managed::fence(path)?;
        Self::read_only_inner(path, lock, idle).map_err(read_only_error)
    }

    /// A guarded read handle without version validation, for diagnostics and
    /// migrations inspecting older schemas. Missing/uninitialized stores are
    /// absent; SQLite may maintain WAL-index caches, never logical contents.
    pub fn open_raw_read_only(path: &Path) -> Result<Option<Connection>, StoreError> {
        Self::open_raw_read_only_locked(path, None)
    }

    pub(super) fn open_raw_read_only_locked(
        path: &Path,
        lock: Option<&crate::sqlite_header::HeaderConnection>,
    ) -> Result<Option<Connection>, StoreError> {
        let read = || -> Result<Option<Connection>, StoreError> {
            if !store_file_present(path)? {
                return Ok(None);
            }
            let conn = open_durable_wait(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                READ_BUSY_WAIT,
                lock,
            )?;
            strict_read::no_ckpt_on_close(&conn)?;
            if !conn.prepare("SELECT 1 FROM sqlite_master")?.exists([])? {
                return Ok(None);
            }
            Ok(Some(conn))
        };
        read().map_err(read_only_error)
    }

    /// [`Store::open_read_only`] bound to a look's SHARED lock
    /// handle so a replacement inode is never read without its lock.
    pub(crate) fn open_read_only_connection_locked(
        path: &Path,
        lock: &crate::sqlite_header::HeaderConnection,
    ) -> Result<Option<Connection>, StoreError> {
        Ok(Self::open_read_only_locked(path, Some(lock))?.map(|store| store.conn))
    }

    fn read_only_inner(
        path: &Path,
        lock: Option<&crate::sqlite_header::HeaderConnection>,
        idle: bool,
    ) -> Result<ReadOnlyOpen, StoreError> {
        if !store_writes_forbidden() && lock.is_none() {
            enum Probed {
                Store(Box<Store>),
                Empty,
                Fallback,
                Idle,
            }
            let live = |canonical: &Path,
                        hdr: &crate::sqlite_header::HeaderConnection,
                        gated: (u64, u64)|
             -> Result<Probed, StoreError> {
                let Some(conn) = Self::open_raw_read_only_locked(canonical, Some(hdr))? else {
                    return Ok(Probed::Empty);
                };
                if crate::activity::identity_at(path)? != Some(gated) {
                    return Err(crate::activity::replaced());
                }
                let Some(ttl) = strict_read::validate_read_only_connection(&conn)? else {
                    return Ok(Probed::Empty);
                };
                Ok(Probed::Store(Box::new(Self {
                    conn,
                    file: Some(gated),
                    ttl,
                    backup: None,
                    backup_weak: false,
                    created_weak: false,
                    ack_grace_ms: 0,
                    pure_reads: true,
                    role_clock: mdkg_format::time::now_ms,
                    cancel: None,
                    _closed: crate::idle_look::CloseRing::default(),
                })))
            };
            match crate::idle_look::probe_idle_wal_or_live(
                path,
                |conn, _| match strict_read::validate_read_only_connection(conn)? {
                    None => Ok(Probed::Empty),
                    // Schema is current and valid on a cold WAL store, or a
                    // rollback-mode one (a handle on it would create both
                    // side files once a writer switched it to WAL).
                    // An `idle` open reports it closed. Otherwise return
                    // Fallback so the caller opens a normal live Store handle
                    // (a schema-8 cold store already errored above with
                    // ReadUpgradeRequired before creating any sidecars!).
                    Some(_) if idle => Ok(Probed::Idle),
                    Some(_) => Ok(Probed::Fallback),
                },
                live,
            )? {
                crate::idle_look::ProbeOutcome::Handled(Probed::Store(s)) => {
                    return Ok(ReadOnlyOpen::Open(s));
                }
                crate::idle_look::ProbeOutcome::Handled(Probed::Idle) => {
                    return Ok(ReadOnlyOpen::Idle);
                }
                crate::idle_look::ProbeOutcome::Handled(Probed::Empty)
                | crate::idle_look::ProbeOutcome::Absent => return Ok(ReadOnlyOpen::Absent),
                crate::idle_look::ProbeOutcome::Handled(Probed::Fallback)
                | crate::idle_look::ProbeOutcome::NormalOpen => {}
            }
        }
        let before = crate::activity::identity_at(path)?;
        let Some(conn) = Self::open_raw_read_only_locked(path, lock)? else {
            return Ok(ReadOnlyOpen::Absent);
        };
        let file = crate::activity::identity_at(path)?;
        if before != file {
            return Err(crate::activity::replaced());
        }
        let Some(ttl) = strict_read::validate_read_only_connection(&conn)? else {
            return Ok(ReadOnlyOpen::Absent);
        };
        Ok(ReadOnlyOpen::Open(Box::new(Self {
            conn,
            file,
            ttl,
            backup: None,
            backup_weak: false,
            created_weak: false,
            ack_grace_ms: 0,
            pure_reads: true,
            role_clock: mdkg_format::time::now_ms,
            cancel: None,
            _closed: crate::idle_look::CloseRing::default(),
        })))
    }

    /// Keep the public name absent until all initial schema and metadata are
    /// committed in one private rollback-mode database. Concurrent creators
    /// publish without replacing each other's stores; unpublished crash debris
    /// is private and is never opened as the coordinator.
    /// Returns whether this open created the store with a plain `fsync`
    /// only ([`PLAIN_FSYNC_ENV`]), a weaker guarantee than the full barrier.
    fn create_if_missing(path: &Path, ttl: Ms) -> Result<bool, StoreError> {
        may_write()?;
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if path.try_exists()? {
            // A store found published may follow a creation whose entry syncs
            // failed: they are made durable again before any write is
            // acknowledged. Idempotent. Only a creation reports a weaker
            // barrier: this open made nothing.
            sync_store_entries(dir)?;
            return Ok(false);
        }
        let staging = dir.join(format!(".mdkg-store-{}", mdkg_format::Uuid7::now()));
        let mut folder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            folder.mode(0o700);
        }
        folder.create(&staging)?;
        let temporary = staging.join("coord.sqlite");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let result = (|| -> Result<bool, StoreError> {
            drop(options.open(&temporary)?);
            injected("creation_file")?;
            let mut conn = open_durable(&temporary, OpenFlags::default())?;
            conn.pragma_update(None, "journal_mode", "DELETE")?;
            injected("creation_opened")?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut committing = false;
            Self::finish_open(tx, path, ttl, false, &mut committing)?;
            conn.close().map_err(|(_, error)| error)?;
            // The full barrier, or with the override a plain fsync, which
            // the open reports.
            let weak = sync(&File::open(&temporary)?, "creation_sync")?;
            match rustix::fs::renameat_with(
                rustix::fs::CWD,
                &temporary,
                rustix::fs::CWD,
                path,
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
            // Made outside WAL mode: ring by hand, for a waiter whose
            // store was removed under it.
            crate::wake::ring(path);
            injected("creation_published")?;
            Ok(sync_store_entries(dir)? | weak)
        })();
        let _ = std::fs::remove_dir_all(&staging);
        result
    }

    /// Opens the store at `path`, creating it if needed. `ttl` (the lease
    /// length) is fixed when the store is created; an existing store keeps
    /// its own. An older store is upgraded only as [`Upgrade::in_force`]
    /// allows: an in-process call's policy, else this process's.
    pub fn open(path: &Path, ttl: Ms) -> Result<Self, StoreError> {
        Self::open_with(path, ttl, Upgrade::in_force())
    }

    /// [`Store::open`] with an explicit upgrade policy.
    pub fn open_with(path: &Path, ttl: Ms, upgrade: Upgrade) -> Result<Self, StoreError> {
        Self::open_between(path, ttl, upgrade, None, || {})
    }

    /// [`Store::open_with`] just after [`check_on_open`] found the store
    /// current (its [`OpenCheck::checked`]): while the store is still the
    /// file that check read, by device and inode, the first upgrade check
    /// is skipped, saving one read-only open. A store replaced since, or
    /// none checked, gets the first check as [`Store::open_with`] does.
    /// The check under the write lock always runs, so a store upgraded or
    /// restored in place since is still refused (or upgraded) before
    /// anything is written, as one changed after the first check is.
    pub fn open_checked(
        path: &Path,
        ttl: Ms,
        upgrade: Upgrade,
        checked: Option<CheckedStore>,
    ) -> Result<Self, StoreError> {
        Self::open_between(path, ttl, upgrade, checked, || {})
    }

    /// [`Store::open_checked`], running `between` after the first upgrade
    /// check and before the write lock: where another process can still
    /// act (tests use it to restore a store at that moment).
    fn open_between(
        path: &Path,
        ttl: Ms,
        upgrade: Upgrade,
        checked: Option<CheckedStore>,
        between: impl FnOnce(),
    ) -> Result<Self, StoreError> {
        // Before the folder or the store is made.
        crate::managed::fence(path)?;
        may_write()?;
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            // Folders made here are the owner's only, as the store files
            // are; an existing folder keeps its mode.
            let mut folder = std::fs::DirBuilder::new();
            folder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                folder.mode(0o700);
            }
            folder.create(dir)?;
        }
        // The store's own marker, read only for a policy it decides, and
        // before a new store is made, so a bad one leaves none behind.
        let managed = upgrade == Upgrade::Standalone && crate::managed::store_managed(path)?;
        let created_weak = Self::create_if_missing(path, ttl)?;
        let refuse = upgrade.refuses(managed);
        // Refused before anything is written, and before this handle
        // touches the store: its close could checkpoint a WAL another
        // process left. Checked again under the write lock, since a
        // restore can swap an older store in until then. Skipped for the
        // file a graph's open check just found current, which that check
        // read the same way, while it's still in WAL mode: a restore in
        // place leaves rollback mode, and gets this check before the move
        // to WAL below changes its journal mode.
        let current = match checked {
            Some(CheckedStore(file)) => {
                crate::activity::identity_at(path)? == Some(file) && in_wal_mode(path)
            }
            None => false,
        };
        let pending = if current { None } else { probe_upgrade(path)? };
        if let Some((from, to)) = pending
            && let Some(refused) = upgrade.refusal(managed, from, to)
        {
            return Err(refused);
        }
        let before = crate::activity::identity_at(path)?;
        let mut conn = open_durable(path, OpenFlags::default())?;
        // Test-only: foreign keys on, so a deferred violation can make the
        // upgrade's own COMMIT fail (`deferred_fk`, below). Outside any
        // transaction, where the pragma takes effect.
        #[cfg(test)]
        if FAIL_AT.with(|f| f.get()) == Some("deferred_fk") {
            conn.pragma_update(None, "foreign_keys", true)?;
        }
        let file = crate::activity::identity_at(path)?;
        if before.is_some() && before != file {
            return Err(crate::activity::replaced());
        }
        between();
        // Every opener moves the store to WAL, which also keeps a restore
        // out while this handle is open (it can't leave WAL mode then). A
        // restore racing this open may be moved too, and then refused
        // below: the journal mode isn't the store's content, no table, row
        // or meta key changes, and every later opener does the same.
        to_wal(&conn)?;
        injected("creation_wal")?;
        // A store from before ids gets one first, so the copy an upgrade
        // takes carries it. A refusing process never upgrades, so it mints
        // one under the write lock below instead, once allowed to go on.
        let known = |c: &Connection| -> Result<bool, StoreError> {
            Ok(meta(c, "schema")?
                .is_some_and(|v| v == SCHEMA_VERSION || UPGRADES_FROM.contains(&v.as_str())))
        };
        let mint = |c: &Connection| -> Result<(), StoreError> {
            if known(c)? && meta(c, "store_id")?.is_none() {
                c.execute(
                    "INSERT OR IGNORE INTO meta (key, value) VALUES ('store_id', ?1)",
                    [mint_store_id(path)],
                )?;
            }
            Ok(())
        };
        if !refuse {
            mint(&conn)?;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending = upgrade_of(&tx)?;
        if let Some((from, to)) = &pending
            && let Some(refused) = upgrade.refusal(managed, from.clone(), to.clone())
        {
            drop(tx);
            // Nothing was written, and closing doesn't checkpoint a WAL
            // another process left.
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )
            .ok();
            return Err(refused);
        }
        if refuse {
            mint(&tx)?;
        }
        // An upgrade first copies the store as it is, inside this same
        // write lock, and goes no further if the copy fails.
        let upgrading = pending.clone();
        let backup = match pending {
            Some((from, to)) => Some(schema::verified_backup(path, &from, &to)?),
            None => None,
        };
        let weak = backup.as_ref().is_some_and(|(_, weak)| *weak);
        let backup = backup.map(|(copy, _)| copy);
        let mut committing = false;
        match Self::finish_open(tx, path, ttl, weak, &mut committing) {
            Ok(ttl) => Ok(Self {
                conn,
                file,
                ttl,
                backup,
                backup_weak: weak,
                created_weak,
                ack_grace_ms: 0,
                pure_reads: false,
                role_clock: mdkg_format::time::now_ms,
                cancel: None,
                _closed: crate::idle_look::CloseRing::writable(path),
            }),
            Err(e) => {
                // The copy goes only when the upgrade failed before its
                // COMMIT was issued: then nothing changed, and the copy
                // would only pile up on retries. An error from COMMIT or
                // after it leaves the outcome unknown, whatever a readback
                // shows (after a failed WAL sync a commit frame can be on
                // disk while the live index still reads schema 3), so the
                // copy stays.
                if let Some(copy) = &backup
                    && upgrading.is_some()
                    && !committing
                {
                    remove_copy(copy);
                }
                Err(e)
            }
        }
    }

    /// Creates or upgrades the tables inside `tx`, and commits. `committing`
    /// is set just before COMMIT is issued, so a caller can tell a failure
    /// before it (nothing changed) from one whose outcome is unknown.
    fn finish_open(
        tx: Transaction<'_>,
        path: &Path,
        ttl: Ms,
        weak_copy: bool,
        committing: &mut bool,
    ) -> Result<Ms, StoreError> {
        tx.execute_batch(SCHEMA)?;
        injected("creation_schema")?;
        tx.execute_batch(crate::mail::MAIL_SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('msg_schema', ?1)",
            params![crate::mail::MAIL_SCHEMA_VERSION],
        )?;
        crate::mail::upgrade(&tx)?;
        // Schema 4's flow tables, Schema 8's watch tables, and
        // Schema 9's boot-disposition table and queue earliest-due indexes.
        schema::create(&tx)?;
        let mail = meta(&tx, "msg_schema")?.unwrap_or_default();
        if mail != crate::mail::MAIL_SCHEMA_VERSION {
            return Err(schema_error(
                "msg_schema",
                &mail,
                crate::mail::MAIL_SCHEMA_VERSION,
            ));
        }
        let version: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get(0)
            })
            .optional()?;
        match version.as_deref() {
            None => {
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES ('schema', ?1), ('ttl', ?2), \
                     ('store_id', ?3)",
                    params![SCHEMA_VERSION, ttl.to_string(), mint_store_id(path)],
                )?;
            }
            Some(SCHEMA_VERSION) => {}
            Some(old) if UPGRADES_FROM.contains(&old) => {
                tx.execute(
                    "UPDATE meta SET value = ?1 WHERE key = 'schema'",
                    params![SCHEMA_VERSION],
                )?;
            }
            Some(other) => return Err(schema_error("schema", other, SCHEMA_VERSION)),
        }
        // A new or upgraded store opens its chain, after the journal it
        // already has; a chain a "3" store already has goes on (genesis
        // writes nothing over a head).
        if version.as_deref() != Some(SCHEMA_VERSION) {
            let store_id = meta(&tx, "store_id")?
                .ok_or_else(|| StoreError::BadMeta("store_id (missing)".into()))?;
            crate::log::genesis(&tx, &store_id, journal_seq(&tx)?)?;
        }
        let ttl: String =
            tx.query_row("SELECT value FROM meta WHERE key = 'ttl'", [], |r| r.get(0))?;
        let ttl = ttl
            .parse()
            .map_err(|_| StoreError::BadMeta(format!("ttl {ttl}")))?;
        if weak_copy {
            // The copy this upgrade relies on settled for a plain fsync
            // (PLAIN_FSYNC_ENV): the store says so for as long as it lives.
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('upgrade_barrier', 'fsync')",
                [],
            )?;
        }
        injected("before_commit")?;
        *committing = true;
        // COMMIT itself failing, with nothing written (the store reads
        // back as it was, yet the outcome counts as unknown).
        injected("commit_failed")?;
        // Test-only: a real COMMIT error, from a deferred foreign key that
        // fails at COMMIT, with SQLite rolling the upgrade back. It does not
        // simulate a failed WAL sync after a commit frame; `after_commit`
        // stands in for that.
        #[cfg(test)]
        if FAIL_AT.with(|f| f.get()) == Some("deferred_fk") {
            tx.execute_batch(
                "CREATE TABLE fk_parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE fk_child (p INTEGER REFERENCES fk_parent (id)
                     DEFERRABLE INITIALLY DEFERRED);
                 INSERT INTO fk_child (p) VALUES (1);",
            )?;
        }
        tx.commit()?;
        // A commit that wrote its frame and then failed (a WAL sync)
        // reports an error although the upgrade may stand.
        injected("after_commit")?;
        Ok(ttl)
    }

    /// Whether this store's file isn't on a filesystem known to give
    /// SQLite's POSIX locking ([`crate::snapshot::known_local_fs`]), or that
    /// can't be told. This check describes an existing handle. Before a
    /// writer or snapshot reader opens a WAL store there, the probe returns
    /// `ReadLockUnconfirmed` even with both side files present. It also
    /// rejects stray side files in rollback mode. An in-memory store is local.
    pub fn lock_unconfirmed(&self) -> bool {
        self.conn
            .path()
            .filter(|p| !p.is_empty())
            .is_some_and(|p| !crate::snapshot::known_local_fs(Path::new(p)).unwrap_or(false))
    }

    /// The copy this open took before upgrading the store, if it did.
    pub fn backup(&self) -> Option<&Path> {
        self.backup.as_deref()
    }

    /// Whether [`Store::backup`]'s copy was synced with a plain fsync only
    /// ([`PLAIN_FSYNC_ENV`]; the upgraded store records it as
    /// `meta.upgrade_barrier`).
    pub fn backup_weak(&self) -> bool {
        self.backup_weak
    }

    /// Whether this open created the store with a plain `fsync` only, where
    /// the file system refused the full barrier and [`PLAIN_FSYNC_ENV`]
    /// accepted the weaker guarantee.
    pub fn created_weak(&self) -> bool {
        self.created_weak
    }

    /// Whether the file at this store's path is still the one this handle
    /// opened: false once it was replaced or removed under it. A caller
    /// holding the store across a wait opens it again then (the doorbell,
    /// `wake`).
    pub fn is_current_file(&self) -> Result<bool, StoreError> {
        let Some(path) = self.conn.path().filter(|p| !p.is_empty()) else {
            return Ok(true);
        };
        Ok(crate::activity::identity_at(Path::new(path))? == self.file)
    }

    /// How many times the store was restored in place (`store restore`):
    /// a reader that saw another number reads another history.
    pub fn restore_generation(&self) -> Result<u64, StoreError> {
        restore_generation(&self.conn)
    }

    /// SQLite's `PRAGMA data_version`: it changes when another connection
    /// commits to the store, never for this connection's own commits, and
    /// reading it takes no lock. A waiter skips its look while it holds
    /// (the doorbell, `wake`).
    pub fn data_version(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Opens the store a repository's worktrees share.
    /// As [`Store::open`], so upgrades follow [`Upgrade::in_force`]: the
    /// in-process call's policy, else this process's.
    pub fn open_for_repo(repo: &Path, ttl: Ms) -> Result<Self, StoreError> {
        Self::open(&git::store_path(repo)?, ttl)
    }

    pub fn ttl(&self) -> Ms {
        self.ttl
    }

    /// Applies one command and records it.
    pub fn execute(&mut self, command: &Command) -> Result<Outcome, StoreError> {
        self.execute_with(|_| Ok(command.clone()))
    }

    /// Builds a command from the locked, current state, then applies and
    /// records it in the same transaction. Nothing else can change the
    /// coordinator between `build` reading it and the command landing.
    pub fn execute_with(
        &mut self,
        build: impl FnOnce(&Coordinator) -> Result<Command, StoreError>,
    ) -> Result<Outcome, StoreError> {
        let ttl = self.ttl;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let (seq, mut coordinator) = load(&tx, ttl)?;
        let command = build(&coordinator)?;
        if may_show_mail(&command) {
            crate::wake::rings_everyone();
        }
        // Every command observes main first; journaling the ones that
        // changed nothing would grow the journal by the graph's size per
        // command. Skipping them keeps replay exact, since state is equal.
        let before = matches!(command, Command::ObserveMain { .. }).then(|| coordinator.clone());
        let outcome = coordinator.apply(&command);
        if before.as_ref() == Some(&coordinator) {
            return Ok(outcome);
        }
        Self::save(&tx, seq + 1, &command, &outcome, &mut coordinator)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Applies `first` and then, when `then` builds one from the state and
    /// `first`'s outcome, a second command, in one transaction: both are
    /// recorded, or neither. A second command that is refused rolls the
    /// first back too ([`Chained::recorded`] false), so no other command can
    /// land between them and none of them is half done.
    pub fn execute_then(
        &mut self,
        first: &Command,
        then: impl FnOnce(&Coordinator, &Outcome) -> Option<Command>,
    ) -> Result<Chained, StoreError> {
        self.execute_then_checked(first, then, None)
    }

    /// [`Store::execute_then`], running `check` before the transaction
    /// commits when both commands were recorded (and only then).
    pub fn execute_then_checked(
        &mut self,
        first: &Command,
        then: impl FnOnce(&Coordinator, &Outcome) -> Option<Command>,
        check: Option<BeforeCommit<'_>>,
    ) -> Result<Chained, StoreError> {
        let mut then = Some(then);
        let mut outcomes = self.execute_chain_completed(
            first,
            |c, o| then.take().and_then(|f| f(c, o)),
            None,
            check,
        )?;
        let recorded = outcomes.recorded;
        let first = outcomes.outcomes.remove(0);
        Ok(Chained {
            first,
            second: outcomes.outcomes.pop(),
            recorded,
            checked: outcomes.checked,
        })
    }

    /// Runs `check` (a node's settle) alone in its own write transaction,
    /// applying no command: commits what it wrote when it passes, and rolls
    /// it back when it refuses (`Ok(false)`) or fails. For `done`'s rerun
    /// on a node whose done file main already holds, which needs no mark
    /// and no work state, only the settle.
    pub fn check_alone(&mut self, check: BeforeCommit<'_>) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !check(&tx)? {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    /// Records one local done revision and clears its temporary status in
    /// one transaction. Repeating the revision retains its first fact position;
    /// this does not repair a done file whose command crashed before marking.
    pub fn complete_local(
        &mut self,
        leaf: &Scope,
        node: &str,
        actor: &str,
        revision: &str,
        now: Ms,
    ) -> Result<Chained, StoreError> {
        self.complete_local_checked(leaf, node, actor, revision, now, None)
    }

    /// [`Store::complete_local`], running `check` (the node's settle)
    /// before the transaction commits, once the completion is recorded.
    pub fn complete_local_checked(
        &mut self,
        leaf: &Scope,
        node: &str,
        actor: &str,
        revision: &str,
        now: Ms,
        check: Option<BeforeCommit<'_>>,
    ) -> Result<Chained, StoreError> {
        let first = Command::SetWork {
            leaf: leaf.clone(),
            status: Some("done".into()),
            changeset: None,
            actor: actor.into(),
            now,
        };
        let mut clear = Some(Command::SetWork {
            leaf: leaf.clone(),
            status: None,
            changeset: None,
            actor: actor.into(),
            now,
        });
        let mut batch = self.execute_chain_completed(
            &first,
            |_, o| {
                if o.error().is_none() {
                    clear.take()
                } else {
                    None
                }
            },
            Some((node, revision)),
            check,
        )?;
        Ok(Chained {
            first: batch.outcomes.remove(0),
            second: batch.outcomes.pop(),
            recorded: batch.recorded,
            checked: batch.checked,
        })
    }

    /// Applies `first`, then each command `next` builds from the state and
    /// the last outcome, until it builds none, all in one transaction. Only
    /// `first` may be refused and still recorded (as `execute` records a
    /// refusal); any later refusal rolls every one of them back.
    pub fn execute_chain(
        &mut self,
        first: &Command,
        next: impl FnMut(&Coordinator, &Outcome) -> Option<Command>,
    ) -> Result<ChainOutcomes, StoreError> {
        self.execute_chain_completed(first, next, None, None)
    }

    /// [`Store::execute_chain`] whose first command `build` makes from
    /// the locked, current state (as [`Store::execute_with`] does), running
    /// `check` before the transaction commits when every command was
    /// recorded.
    pub fn execute_with_chain(
        &mut self,
        build: impl FnOnce(&Coordinator) -> Result<Command, StoreError>,
        next: impl FnMut(&Coordinator, &Outcome) -> Option<Command>,
        check: Option<BeforeCommit<'_>>,
    ) -> Result<ChainOutcomes, StoreError> {
        self.execute_built_chain(build, next, None, check)
    }

    /// Like [`Store::execute_with_chain`], except `build` returns `Ok(None)`
    /// when the locked state needs no command: the transaction is dropped with
    /// nothing written and this returns `Ok(None)`.
    pub fn execute_with_optional_chain(
        &mut self,
        build: impl FnOnce(&Coordinator) -> Result<Option<Command>, StoreError>,
        next: impl FnMut(&Coordinator, &Outcome) -> Option<Command>,
        check: Option<BeforeCommit<'_>>,
    ) -> Result<Option<ChainOutcomes>, StoreError> {
        let ttl = self.ttl;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let (seq, coordinator) = load(&tx, ttl)?;
        let Some(first) = build(&coordinator)? else {
            return Ok(None);
        };
        Self::commit_chain(tx, seq, coordinator, &first, next, None, check).map(Some)
    }

    fn execute_chain_completed(
        &mut self,
        first: &Command,
        next: impl FnMut(&Coordinator, &Outcome) -> Option<Command>,
        completion: Option<(&str, &str)>,
        check: Option<BeforeCommit<'_>>,
    ) -> Result<ChainOutcomes, StoreError> {
        self.execute_built_chain(|_| Ok(first.clone()), next, completion, check)
    }

    fn execute_built_chain(
        &mut self,
        build: impl FnOnce(&Coordinator) -> Result<Command, StoreError>,
        next: impl FnMut(&Coordinator, &Outcome) -> Option<Command>,
        completion: Option<(&str, &str)>,
        check: Option<BeforeCommit<'_>>,
    ) -> Result<ChainOutcomes, StoreError> {
        let ttl = self.ttl;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let (seq, coordinator) = load(&tx, ttl)?;
        let first = build(&coordinator)?;
        Self::commit_chain(tx, seq, coordinator, &first, next, completion, check)
    }

    fn commit_chain(
        tx: Transaction<'_>,
        mut seq: i64,
        mut coordinator: Coordinator,
        first: &Command,
        mut next: impl FnMut(&Coordinator, &Outcome) -> Option<Command>,
        completion: Option<(&str, &str)>,
        check: Option<BeforeCommit<'_>>,
    ) -> Result<ChainOutcomes, StoreError> {
        if may_show_mail(first) {
            crate::wake::rings_everyone();
        }
        let mut outcome = coordinator.apply(first);
        let first_seq = seq + 1;
        seq += 1;
        Self::save_record(&tx, seq, first, &outcome, &mut coordinator)?;
        let mut outcomes = vec![outcome.clone()];
        while let Some(command) = next(&coordinator, &outcome) {
            if may_show_mail(&command) {
                crate::wake::rings_everyone();
            }
            outcome = coordinator.apply(&command);
            outcomes.push(outcome.clone());
            if outcome.error().is_some() {
                // Dropping the transaction rolls every command back.
                return Ok(ChainOutcomes {
                    outcomes,
                    recorded: false,
                    checked: true,
                });
            }
            seq += 1;
            Self::save_record(&tx, seq, &command, &outcome, &mut coordinator)?;
        }
        Self::save_snapshot(&tx, seq, &coordinator)?;
        let all = outcomes.iter().all(|o| o.error().is_none());
        if all
            && let Some((node, revision)) = completion
            && let Command::SetWork { leaf, .. } = first
        {
            crate::activity::record_completion(&tx, first_seq, leaf.as_str(), node, revision)?;
        }
        // The check sees everything this transaction wrote; a refusal
        // drops the transaction, which rolls every command back.
        if all
            && let Some(check) = check
            && !check(&tx)?
        {
            return Ok(ChainOutcomes {
                outcomes,
                recorded: false,
                checked: false,
            });
        }
        tx.commit()?;
        Ok(ChainOutcomes {
            outcomes,
            recorded: true,
            checked: true,
        })
    }

    /// Reads `refname` under `prefix` and applies it as an observation of
    /// main, inside the write transaction.
    pub fn observe_main(
        &mut self,
        repo: &Path,
        refname: &str,
        prefix: &str,
    ) -> Result<Outcome, StoreError> {
        // The digest cache sits beside the store file (none for a store
        // without one, such as an in-memory store).
        let cache = self
            .conn
            .path()
            .filter(|p| !p.is_empty())
            .and_then(|p| Path::new(p).parent())
            .map(|dir| dir.join(crate::digest_cache::FILE));
        self.execute_with(|coordinator| {
            // Open changesets whose commit main has merged: settled by
            // history. A commit git can't find (a dropped branch) isn't.
            let open: std::collections::BTreeSet<String> = coordinator
                .settlement_queue()
                .into_iter()
                .filter_map(|c| c.source.as_ref())
                .map(|s| s.commit.clone())
                .collect();
            let merged = open
                .into_iter()
                .filter(|commit| {
                    mdkg_git::history::is_ancestor_of(repo, commit, refname).unwrap_or(false)
                })
                .collect();
            Ok(Command::ObserveMain {
                observation: Observation {
                    read_generation: coordinator.generation(),
                    leaves: git::leaves_cached(repo, refname, prefix, cache.as_deref())?,
                    merged,
                    prefix: Some(Scope::new(prefix)),
                },
            })
        })
    }

    /// The current state, for queries. The state and the journal are read
    /// in one transaction, so a writer in another worktree can't land
    /// between them.
    pub fn coordinator(&self) -> Result<Coordinator, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let (_, coordinator) = load(&tx, self.ttl)?;
        tx.finish()?;
        Ok(coordinator)
    }

    /// Coordinator state and API event-stream head from one read transaction.
    /// This read has no expiry, observation, purge or journal effects.
    pub fn coordinator_with_cursor(&self) -> Result<(Coordinator, String), StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        check_schema(&tx)?;
        let (_, coordinator) = load(&tx, self.ttl)?;
        let cursor = crate::events::head_in(&tx)?.encode();
        tx.finish()?;
        Ok((coordinator, cursor))
    }

    /// Receipt baseline before a turn, bound to this store and log history.
    /// Opens no store and changes no coordinator state or expiry records.
    pub fn activity_cursor(&self) -> Result<crate::ActivityCursor, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let (seq, _) = load(&tx, self.ttl)?;
        let cursor = crate::activity::cursor(&tx, self.file, seq)?;
        tx.finish()?;
        Ok(cursor)
    }

    /// Native journal activity since `after`, and active leases at `now`,
    /// from one read transaction. Refuses a replaced history or an interval
    /// that exceeds its read limits, rather than reporting incomplete facts.
    pub fn activity_since(
        &self,
        after: &crate::ActivityCursor,
        actor: &str,
        now: Ms,
    ) -> Result<crate::ActivitySnapshot, StoreError> {
        self.activity_since_with(after, actor, now, || {})
    }

    fn activity_since_with(
        &self,
        after: &crate::ActivityCursor,
        actor: &str,
        now: Ms,
        between: impl FnOnce(),
    ) -> Result<crate::ActivitySnapshot, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let (seq, state) = load(&tx, self.ttl)?;
        between();
        let through = crate::activity::cursor(&tx, self.file, seq)?;
        let activity = crate::activity::read(&tx, &state, through, after, actor, now)?;
        tx.finish()?;
        Ok(activity)
    }

    /// Every journal entry in order.
    pub fn journal(&self) -> Result<Vec<(i64, Command, Outcome)>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        check_schema(&tx)?;
        let journal = journal_on(&tx)?;
        tx.finish()?;
        Ok(journal)
    }

    /// Replays the journal into a fresh coordinator, checking that every
    /// command gives its recorded outcome.
    pub fn replay(&self) -> Result<Coordinator, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        check_schema(&tx)?;
        let replayed = replay_on(&tx, self.ttl)?;
        tx.finish()?;
        Ok(replayed)
    }

    /// Checks that the stored state equals a replay of the journal, both
    /// read in one transaction.
    pub fn verify(&self) -> Result<(), StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let (_, stored) = load(&tx, self.ttl)?;
        let replayed = replay_on(&tx, self.ttl)?;
        tx.finish()?;
        if stored != replayed {
            return Err(StoreError::SnapshotDiffers);
        }
        Ok(())
    }

    /// Recreates the state snapshot from the journal (for a lost or damaged
    /// snapshot). The journal is read inside the write transaction, so no
    /// command can land between the replay and the save.
    pub fn rebuild(&mut self) -> Result<Coordinator, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_schema(&tx)?;
        let replayed = replay_on(&tx, self.ttl)?;
        let seq = journal_seq(&tx)?;
        tx.execute(
            "INSERT INTO state (id, seq, coordinator) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET seq = excluded.seq, coordinator = excluded.coordinator",
            params![seq, serde_json::to_string(&replayed)?],
        )?;
        tx.commit()?;
        Ok(replayed)
    }
}

/// What [`Store::verify_log`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogReport {
    pub store: String,
    /// Records in the chain.
    pub count: u64,
    /// The last record's hash.
    pub head: String,
    /// The journal entry the chain starts after.
    pub journal_from: i64,
}

impl Store {
    /// The store's own id (`store_id`), which its chain's genesis names.
    pub fn store_id(&self) -> Result<String, StoreError> {
        meta(&self.conn, "store_id")?
            .ok_or_else(|| StoreError::BadMeta("store_id (missing)".into()))
    }

    /// The chain's last record, as `(seq, hash)`.
    pub fn log_head(&self) -> Result<(u64, String), StoreError> {
        check_schema(&self.conn)?;
        crate::log::head(&self.conn)?.ok_or_else(|| StoreError::Log("the chain is empty".into()))
    }

    /// Every record's canonical text, in seq order, read in one
    /// transaction.
    pub fn log_texts(&self) -> Result<Vec<String>, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        check_schema(&tx)?;
        let texts = crate::log::texts(&tx)?
            .into_iter()
            .map(|(_, _, t)| t)
            .collect();
        tx.finish()?;
        Ok(texts)
    }

    /// Compacts the chain at a milestone: appends a `log.checkpoint` that
    /// summarizes, in at most 150 words, every record since the last one
    /// and cites their first and last hashes. None when nothing came
    /// since the last checkpoint. Raw records are kept for verification.
    pub fn checkpoint(&mut self) -> Result<Option<crate::log::Checkpoint>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_schema(&tx)?;
        let made = crate::log::checkpoint(&tx)?;
        tx.commit()?;
        Ok(made)
    }

    /// Lease holds, conflicts and waits per scope from `since_ms` on, read
    /// from this store's coordinator records in the log (imported records
    /// left out), in one transaction.
    /// `now` decides which leases are still held.
    pub fn lease_stats(
        &self,
        since_ms: u64,
        now: Ms,
    ) -> Result<crate::lease_stats::LeaseStats, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        check_schema(&tx)?;
        let records = crate::log::lease_records(&tx)?;
        let (_, state) = load(&tx, self.ttl)?;
        tx.finish()?;
        let lookup =
            |id: &mdkg_coord::LeaseId| state.lease(id).map(|l| (l.status, l.deadline, l.reason));
        Ok(crate::lease_stats::compute(
            &records, since_ms, now, &lookup,
        ))
    }

    /// The `log.import` marker an import wrote, as `(seq, hash)`, if
    /// `import_id` was imported.
    pub fn import_marker(&self, import_id: &str) -> Result<Option<(u64, String)>, StoreError> {
        check_schema(&self.conn)?;
        let mut stmt = self.conn.prepare(
            "SELECT record FROM log WHERE record LIKE '%\"kind\":\"log.import\"%' ORDER BY seq",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            let (record, hash) = mdkg_log::record::Record::parse(&row?)
                .map_err(|e| StoreError::Log(e.to_string()))?;
            if record.kind == "log.import"
                && record
                    .body
                    .get("import_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(import_id)
            {
                return Ok(Some((record.seq, hash)));
            }
        }
        Ok(None)
    }

    /// Appends records from before the log (an import by `migrate`) in one
    /// transaction: a `log.import` marker and then the records, each with
    /// its own time and actor. Importing the same `import_id` again
    /// appends nothing, so a crashed import can simply run again.
    pub fn import_records(
        &mut self,
        import_id: &str,
        records: &[crate::log::Imported],
    ) -> Result<crate::log::ImportOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_schema(&tx)?;
        let outcome = crate::log::import(&tx, import_id, records)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Checks the chain: every record canonical, its stored seq and hash
    /// its own, linked from a genesis naming this store, ending where the
    /// store last noted its head, and exactly one record per journal entry
    /// after the genesis, in order, carrying that entry's command and
    /// outcome. Read in one transaction.
    pub fn verify_log(&self) -> Result<LogReport, StoreError> {
        self.verified_log().map(|(report, _)| report)
    }

    /// [`Store::verify_log`], also returning the canonical texts it
    /// verified, so a bundle and its receipt come from one read.
    pub fn verified_log(&self) -> Result<(LogReport, Vec<String>), StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let log = crate::snapshot::read_log(&tx)?;
        tx.finish()?;
        log.verify()
    }
}

/// Every journal entry as JSON, in order, for comparing with records.
pub(crate) fn journal_rows(
    conn: &Connection,
) -> Result<Vec<(i64, serde_json::Value, serde_json::Value)>, StoreError> {
    let mut stmt = conn.prepare("SELECT seq, command, outcome FROM journal ORDER BY seq")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (seq, command, outcome) = row?;
        out.push((
            seq,
            serde_json::from_str(&command)?,
            serde_json::from_str(&outcome)?,
        ));
    }
    Ok(out)
}

fn journal_on(conn: &Connection) -> Result<Vec<(i64, Command, Outcome)>, StoreError> {
    {
        let mut stmt = conn.prepare("SELECT seq, command, outcome FROM journal ORDER BY seq")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut entries = Vec::new();
        for row in rows {
            let (seq, command, outcome) = row?;
            entries.push((
                seq,
                serde_json::from_str(&command)?,
                serde_json::from_str(&outcome)?,
            ));
        }
        Ok(entries)
    }
}

fn replay_on(conn: &Connection, ttl: Ms) -> Result<Coordinator, StoreError> {
    let mut coordinator = Coordinator::new(ttl);
    for (seq, command, recorded) in journal_on(conn)? {
        if coordinator.apply(&command) != recorded {
            return Err(StoreError::ReplayDiverged(seq));
        }
        coordinator.drain_events();
    }
    Ok(coordinator)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This process's policy comes from what its host said
    /// (`--allow-store-upgrade`, the switch), never from where its binary
    /// is: unflagged it's standalone, which the store's marker decides;
    /// flagged it's allowed; the host's switch holds either. Any value but
    /// empty or `0` sets the switch.
    #[test]
    fn the_process_policy_is_the_hosts_never_the_install_locations() {
        assert_eq!(Upgrade::of(false, false), Upgrade::Standalone);
        assert_eq!(Upgrade::of(true, false), Upgrade::Allow);
        assert_eq!(Upgrade::of(false, true), Upgrade::Held);
        assert_eq!(Upgrade::of(true, true), Upgrade::Held);
        // A test binary is a build-folder build: before the managed marker
        // it refused; it's standalone now, as an installed one is.
        assert_eq!(Upgrade::for_this_process(), Upgrade::Standalone);
        let set = |v: &str| switch_set(Some(std::ffi::OsStr::new(v)));
        assert!(!switch_set(None));
        assert!(!set(""));
        assert!(!set("0"));
        for v in ["1", "true", "yes", "host"] {
            assert!(set(v), "{v}");
        }
        let held = StoreError::UpgradeHeld {
            from: "6+msg5".into(),
            to: "7+msg5".into(),
        }
        .to_string();
        assert!(held.contains(REFUSE_UPGRADE_ENV), "{held}");
        assert!(held.contains("activation"), "{held}");
    }

    /// The structure check's written-out columns are exactly what this
    /// build's creation definitions make, for every table they make.
    #[test]
    fn the_reference_columns_are_the_schema_s() {
        let built = build_reference_columns().expect("reference");
        for (table, columns) in REFERENCE_COLUMNS
            .iter()
            .chain(schema::REFERENCE_COLUMNS.iter())
        {
            let made: Vec<String> = built
                .get(*table)
                .unwrap_or_else(|| panic!("the schema makes no table {table}"))
                .iter()
                .map(|(c, (k, n, p))| format!("{:?}", (c.as_str(), k.as_str(), *n, *p)))
                .collect();
            let listed: Vec<String> = columns.iter().map(|c| format!("{c:?}")).collect();
            assert_eq!(listed, made, "REFERENCE_COLUMNS for {table}");
        }
        for table in built.keys().filter(|t| !t.starts_with("sqlite_")) {
            assert!(
                reference_columns(table).is_some(),
                "REFERENCE_COLUMNS has no {table}"
            );
        }
    }

    #[test]
    fn dangling_store_links_refuse_initialization_advice_on_every_read() {
        use std::os::unix::fs::symlink;
        for parent in [false, true] {
            let dir = std::env::temp_dir()
                .join(format!("mdkg-dangling-read-{}", mdkg_format::Uuid7::now()));
            let folder = dir.join("mdkg");
            let path = folder.join("coord.sqlite");
            drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
            let graph = "0192f3a4-0000-7000-8000-000000000c01";
            let mut reader = crate::events::Reader::open(&path, graph, None).unwrap();
            let missing = dir.join("missing-target");
            let link = if parent { &folder } else { &path };
            if parent {
                std::fs::remove_dir_all(&folder).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            symlink(&missing, link).unwrap();
            for error in [
                Store::open_read_only(&path).unwrap_err(),
                crate::events::head(&path).unwrap_err(),
            ] {
                assert!(error.to_string().contains("restore"), "{error}");
                assert!(!error.to_string().contains("initialize"), "{error}");
            }
            for error in [
                crate::events::Reader::open(&path, graph, None).unwrap_err(),
                reader.poll(1).unwrap_err(),
            ] {
                let crate::events::ReadError::Store(error) = error else {
                    panic!("{error:?}");
                };
                assert!(error.to_string().contains("restore"), "{error}");
            }
            assert!(std::fs::symlink_metadata(link).unwrap().is_symlink());
            assert!(!missing.exists());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn malformed_current_tables_are_refused_before_schema_ddl() {
        for sql in [
            "DROP TABLE journal; CREATE VIEW journal AS SELECT 0 AS seq, '' AS command, '' AS outcome;",
            "DROP TABLE journal; CREATE TABLE journal(seq INTEGER PRIMARY KEY, command INTEGER, outcome TEXT NOT NULL);",
        ] {
            let dir =
                std::env::temp_dir().join(format!("mdkg-structure-{}", mdkg_format::Uuid7::now()));
            let path = dir.join("coord.sqlite");
            drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(sql).unwrap();
            drop(conn);
            let before = std::fs::read(&path).unwrap();
            for upgrade in [Upgrade::Allow, Upgrade::Refuse] {
                assert!(matches!(
                    Store::open_with(&path, 100, upgrade),
                    Err(StoreError::BadMeta(_))
                ));
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn version_specific_structure_keeps_supported_upgrade_paths() {
        for version in ["1", "2", "3"] {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-legacy-structure-{}",
                mdkg_format::Uuid7::now()
            ));
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join("coord.sqlite");
            schema_3_at(&path);
            let conn = Connection::open(&path).unwrap();
            conn.execute("UPDATE meta SET value=?1 WHERE key='schema'", [version])
                .unwrap();
            if version != "3" {
                conn.execute_batch(
                    "DROP TABLE log; DELETE FROM meta WHERE key IN ('store_id','log_head');",
                )
                .unwrap();
            }
            drop(conn);
            let store = Store::open_with(&path, 999, Upgrade::Allow).unwrap();
            assert_eq!(store.ttl(), 1000);
            assert!(store.backup().is_some());
            drop(store);
            assert!(Store::open_read_only(&path).unwrap().is_some());
            std::fs::remove_dir_all(dir).unwrap();
        }
        for version in ["1", "2", "3", "4"] {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-legacy-mail-shape-{}",
                mdkg_format::Uuid7::now()
            ));
            let path = dir.join("coord.sqlite");
            drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
            let conn = Connection::open(&path).unwrap();
            conn.execute("UPDATE meta SET value=?1 WHERE key='msg_schema'", [version])
                .unwrap();
            conn.execute_batch("DROP TABLE msg_decisions;").unwrap();
            if version == "1" {
                conn.execute_batch("ALTER TABLE msg_messages DROP COLUMN request_digest;")
                    .unwrap();
            }
            if matches!(version, "1" | "2") {
                conn.execute_batch("ALTER TABLE msg_deliveries DROP COLUMN acked_via;")
                    .unwrap();
            }
            if version != "4" {
                conn.execute_batch("ALTER TABLE msg_deliveries DROP COLUMN shown_ms;")
                    .unwrap();
            }
            drop(conn);
            let store = Store::open_with(&path, 999, Upgrade::Allow).unwrap();
            assert_eq!(store.ttl(), 100);
            assert!(store.backup().is_some());
            drop(store);
            assert!(Store::open_read_only(&path).unwrap().is_some());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn upgrades_refuse_incompatible_future_objects_before_changing_versions() {
        for version in ["1", "4"] {
            let dir = std::env::temp_dir()
                .join(format!("mdkg-future-shape-{}", mdkg_format::Uuid7::now()));
            let path = dir.join("coord.sqlite");
            drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
            let conn = Connection::open(&path).unwrap();
            conn.execute("UPDATE meta SET value=?1 WHERE key='msg_schema'", [version])
                .unwrap();
            if version == "1" {
                let schema: String = conn
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE name='msg_messages'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                conn.execute_batch("DROP TABLE msg_messages;").unwrap();
                conn.execute_batch(
                    &schema.replace("request_digest TEXT NOT NULL", "request_digest INTEGER"),
                )
                .unwrap();
            } else {
                conn.execute_batch("DROP TABLE msg_decisions; CREATE TABLE msg_decisions(seq INTEGER PRIMARY KEY, provenance INTEGER);").unwrap();
            }
            drop(conn);
            assert!(matches!(
                Store::open_with(&path, 100, Upgrade::Allow),
                Err(StoreError::BadMeta(_))
            ));
            let conn = Connection::open(&path).unwrap();
            assert_eq!(meta(&conn, "msg_schema").unwrap().as_deref(), Some(version));
            drop(conn);
            assert!(matches!(
                Store::open_with(&path, 100, Upgrade::Allow),
                Err(StoreError::BadMeta(_))
            ));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn foreign_refusals_preserve_committed_data_through_native_recovery() {
        fn logical(conn: &Connection) -> (Vec<(String, String)>, Vec<String>) {
            let schema = conn.prepare("SELECT name,sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name")
                .unwrap().query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap();
            let rows = conn
                .prepare("SELECT value FROM foreign_data ORDER BY value")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            (schema, rows)
        }
        for mode in ["hot", "wal"] {
            for upgrade in [Upgrade::Allow, Upgrade::Refuse] {
                let dir = std::env::temp_dir().join(format!(
                    "mdkg-foreign-journal-{}",
                    mdkg_format::Uuid7::now()
                ));
                std::fs::create_dir(&dir).unwrap();
                let source = dir.join("source.sqlite");
                let path = dir.join("coord.sqlite");
                let writer = Connection::open(&source).unwrap();
                if mode == "wal" {
                    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
                }
                writer.execute_batch("CREATE TABLE foreign_data(value TEXT); INSERT INTO foreign_data VALUES ('preserve'); CREATE UNIQUE INDEX entries_request ON foreign_data(value); CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL); INSERT INTO meta VALUES('schema','4'),('msg_schema','5'),('ttl','100');").unwrap();
                let expected = logical(&writer);
                if mode == "hot" {
                    writer
                        .execute_batch("PRAGMA cache_size=1; BEGIN IMMEDIATE;")
                        .unwrap();
                    for seq in 0..200 {
                        writer
                            .execute(
                                "INSERT INTO foreign_data VALUES(?1)",
                                [format!("uncommitted{seq}{}", "x".repeat(4000))],
                            )
                            .unwrap();
                    }
                    std::fs::copy(&source, &path).unwrap();
                    std::fs::copy(
                        dir.join("source.sqlite-journal"),
                        dir.join("coord.sqlite-journal"),
                    )
                    .unwrap();
                    writer.execute_batch("ROLLBACK;").unwrap();
                } else {
                    std::fs::copy(&source, &path).unwrap();
                    std::fs::copy(dir.join("source.sqlite-wal"), dir.join("coord.sqlite-wal"))
                        .unwrap();
                    std::fs::write(dir.join("coord.sqlite-shm"), vec![0; 32768]).unwrap();
                }
                drop(writer);
                let files = || {
                    ["", "-journal", "-wal"].map(|end| std::fs::read(side_path(&path, end)).ok())
                };
                let before = files();
                assert!(
                    matches!(
                        Store::open_with(&path, 100, upgrade),
                        Err(StoreError::BadMeta(_))
                    ),
                    "{mode}"
                );
                // Refused untouched: recovery ran only in a copy, and
                // SQLite's own recovery still finds the committed data.
                assert_eq!(files(), before, "{mode}");
                assert_eq!(recovery_files(&dir), Vec::<String>::new(), "{mode}");
                let native = Connection::open(&path).unwrap();
                assert_eq!(logical(&native), expected, "{mode}");
                drop(native);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn read_only_store_refuses_directories_and_zero_length_special_files() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-special-store-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let fifo = dir.join("coord.sqlite");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(std::fs::metadata(&fifo).unwrap().len(), 0);
        assert!(Store::open_read_only(&fifo).is_err());
        assert!(Store::open_read_only(&dir).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creating_through_a_link_does_not_narrow_the_target_folder() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir =
            std::env::temp_dir().join(format!("mdkg-linked-parent-{}", mdkg_format::Uuid7::now()));
        let target = dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("mdkg");
        symlink(&target, &link).unwrap();
        drop(Store::open_with(&link.join("coord.sqlite"), 100, Upgrade::Refuse).unwrap());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_bare_store_filename_does_not_narrow_its_working_directory() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "MDKG_TEST_BARE_STORE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            drop(Store::open_with(Path::new("coord.sqlite"), 100, Upgrade::Refuse).unwrap());
            assert!(
                Store::open_read_only(Path::new("coord.sqlite"))
                    .unwrap()
                    .is_some()
            );
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("mdkg-bare-store-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(&dir)
            .env(CHILD, "1")
            .args([
                "--exact",
                "store::tests::a_bare_store_filename_does_not_narrow_its_working_directory",
                "--test-threads=1",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The folders an open creates for the store (`.git/mdkg`)
    /// are 0700; an existing one keeps its mode.
    #[cfg(unix)]
    #[test]
    fn a_created_store_folder_is_the_owners_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir =
            std::env::temp_dir().join(format!("mdkg-store-folder-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("mdkg/coord.sqlite");
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join("mdkg")), 0o700);
        assert_eq!(mode(&dir), 0o755);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `--read-only` (forbid_store_writes): every way this crate writes a
    /// store is refused before it writes, a missing store's folder isn't
    /// made, and read-only opens of a held store still work. The store's bytes and its
    /// WAL's content are unchanged.
    #[test]
    fn forbidden_writes_are_refused_before_anything_is_written() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-forbid-writes-{}", mdkg_format::Uuid7::now()));
        let path = dir.join("mdkg").join("coord.sqlite");
        let mut writer = Store::open_with(&path, 100, Upgrade::Allow).unwrap();
        writer
            .execute(&Command::Register {
                leaf: Scope::new("work/a"),
                content: "work/a@0".into(),
            })
            .unwrap();
        // Held, as a live store's long-lived connections hold it: a store
        // no connection holds has no side files, and a read-only open
        // refuses it (the next test).
        let _held = writer;
        let bytes = || {
            let mut wal = path.as_os_str().to_owned();
            wal.push("-wal");
            (
                std::fs::read(&path).unwrap(),
                std::fs::read(&wal).unwrap_or_default(),
            )
        };
        let before = bytes();
        assert!(!store_writes_forbidden());
        forbid_store_writes();
        assert!(store_writes_forbidden());
        let forbidden = |result: Result<(), StoreError>| {
            assert!(
                matches!(result, Err(StoreError::WritesForbidden)),
                "{result:?}"
            );
        };
        for upgrade in [Upgrade::Allow, Upgrade::Refuse] {
            forbidden(Store::open_with(&path, 100, upgrade).map(drop));
        }
        let elsewhere = dir.join("other").join("coord.sqlite");
        forbidden(Store::open_with(&elsewhere, 100, Upgrade::Allow).map(drop));
        assert!(!dir.join("other").exists(), "no folder made");
        forbidden(Store::try_record_observation(&path, &Observation::default()).map(drop));
        forbidden(snapshot(&path, "manual").map(drop));
        forbidden(restore(&path, &path).map(drop));
        forbidden(
            open_durable(&path, OpenFlags::default())
                .map(drop)
                .map_err(StoreError::from),
        );
        forbidden(
            open_durable(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map(drop)
                .map_err(StoreError::from),
        );
        assert!(
            StoreError::WritesForbidden
                .to_string()
                .contains("--read-only")
        );
        let reader = Store::open_read_only(&path).unwrap().unwrap();
        assert!(
            reader
                .coordinator()
                .unwrap()
                .leaf(&Scope::new("work/a"))
                .is_some()
        );
        drop(reader);
        assert!(stored_label(&path).unwrap().is_some());
        assert!(bytes() == before, "the store is unchanged");
        let names: Vec<_> = std::fs::read_dir(dir.join("mdkg"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| {
                !matches!(
                    n.as_str(),
                    "coord.sqlite" | "coord.sqlite-wal" | "coord.sqlite-shm"
                )
            })
            .collect();
        assert!(names.is_empty(), "no copies or staging: {names:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// With writes forbidden, a session of read-only opens and version
    /// reads, and one refused write, leaves the store's bytes and its side
    /// files as they were, while another connection holds the store (as a
    /// live store's long-lived ones do). With no connection left, the store
    /// has no side files, and the same reads are refused, creating none.
    #[test]
    fn a_read_only_session_writes_nothing_and_creates_no_side_file() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-ro-session-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let side = |end: &str| dir.join(format!("coord.sqlite{end}"));
        let snap = || {
            (
                std::fs::read(&path).unwrap(),
                side("-wal").exists(),
                side("-shm").exists(),
            )
        };
        let held = Store::open(&path, 1000).unwrap();
        let before = snap();
        assert!(before.1 && before.2, "an open store has both side files");
        forbid_store_writes();
        for _ in 0..3 {
            assert!(Store::open_read_only(&path).unwrap().is_some());
            assert!(Store::open_raw_read_only(&path).unwrap().is_some());
            assert!(stored_label(&path).unwrap().is_some());
            assert_eq!(check_on_open(&path).unwrap().upgrade, None);
        }
        assert!(matches!(
            Store::open(&path, 1000),
            Err(StoreError::WritesForbidden)
        ));
        assert_eq!(snap(), before, "nothing written or created");
        assert_eq!(take_side_files_created(), vec![], "none appeared");

        // The last connection's close folds the WAL in and deletes both.
        drop(held);
        let before = snap();
        assert!(!before.1 && !before.2, "a closed store has no side files");
        let e = Store::open_read_only(&path).map(drop).unwrap_err();
        assert!(matches!(e, StoreError::ReadIdleWal), "{e}");
        assert!(matches!(
            Store::open_raw_read_only(&path),
            Err(StoreError::ReadIdleWal)
        ));
        assert!(matches!(stored_label(&path), Err(StoreError::ReadIdleWal)));
        assert!(matches!(check_on_open(&path), Err(StoreError::ReadIdleWal)));
        assert_eq!(snap(), before, "nothing created");
        std::fs::write(side("-wal"), []).unwrap();
        assert!(matches!(
            Store::open_read_only(&path),
            Err(StoreError::ReadWouldCreate("-shm"))
        ));
        assert!(!side("-shm").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// B3: on an idle WAL store, the snapshot preflight's open
    /// ([`Store::open_read_only_unless_idle`]) and a scoped read
    /// ([`Store::with_read_only`]) create no side file and change no byte;
    /// the check counts no open, since it gives no handle. N1: a writer
    /// still makes both side files, as SQLite's WAL mode requires, and
    /// while they exist the preflight gets a handle.
    #[test]
    fn an_idle_store_is_read_without_side_files_and_a_writer_still_makes_them() {
        let dir = scratch("b3-idle");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let sides = || ["-wal", "-shm"].map(|end| dir.join(format!("coord.sqlite{end}")).exists());
        drop(Store::open(&path, 1000).unwrap());
        assert_eq!(sides(), [false, false], "a closed store is idle");
        let bytes = std::fs::read(&path).unwrap();
        let opens = read_only_opens_on_this_thread();
        assert!(matches!(
            Store::open_read_only_unless_idle(&path).unwrap(),
            ReadOnlyOpen::Idle
        ));
        assert_eq!(read_only_opens_on_this_thread(), opens, "no handle given");
        let id = Store::with_read_only(&path, |store| store.store_id())
            .unwrap()
            .expect("an idle store reads");
        assert_eq!(read_only_opens_on_this_thread(), opens + 1, "one read");
        assert_eq!(sides(), [false, false], "the reads created no side file");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "and wrote nothing");

        let writer = Store::open(&path, 1000).unwrap();
        assert_eq!(sides(), [true, true], "a writer makes both side files");
        match Store::open_read_only_unless_idle(&path).unwrap() {
            ReadOnlyOpen::Open(store) => assert_eq!(store.store_id().unwrap(), id),
            other => panic!("a live store gives a handle: {other:?}"),
        }
        drop(writer);
        assert_eq!(sides(), [false, false], "the last close removes them");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A writer that switches a rollback-mode store to WAL
    /// and closes, once the probe has looked at its format, can't make the
    /// read create the side files. The probe's SHARED lock is held from the
    /// look through the read, so the switch waits on it (with no busy wait,
    /// it's refused at once). The preflight gives no handle on a
    /// rollback-mode store, since a writer could switch it after the check.
    #[test]
    fn a_rollback_store_is_read_under_the_probes_lock_against_a_switch_to_wal() {
        use crate::idle_look::trace::{self, Point};
        use std::cell::Cell;
        use std::rc::Rc;
        let dir = scratch("b3-rollback");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let sides = || ["-wal", "-shm"].map(|end| dir.join(format!("coord.sqlite{end}")).exists());
        let header = |path: &Path| std::fs::read(path).unwrap()[18..20].to_vec();
        let id = Store::open(&path, 1000).unwrap().store_id().unwrap();
        {
            let c = Connection::open(&path).unwrap();
            let mode: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
        }
        assert_eq!(header(&path), [1, 1], "rollback mode");
        assert_eq!(sides(), [false, false]);
        // A writer switching the store to WAL, then closing: whether it could.
        let switch = {
            let path = path.clone();
            move || -> bool {
                let c = Connection::open(&path).unwrap();
                c.busy_timeout(Duration::ZERO).unwrap();
                let switched = c
                    .query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
                    .is_ok_and(|mode| mode == "wal");
                if switched {
                    c.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
                        .unwrap();
                }
                switched
            }
        };
        let switched = Rc::new(Cell::new(None));
        let on_inspected = || {
            let (switched, switch) = (Rc::clone(&switched), switch.clone());
            trace::on(Point::Inspected, move || switched.set(Some(switch())));
        };

        on_inspected();
        let mut during = None;
        let read = Store::with_read_only(&path, |store| {
            during = Some(sides());
            store.store_id()
        })
        .unwrap();
        assert_eq!(
            switched.take(),
            Some(false),
            "the switch waited on the lock"
        );
        assert_eq!(read.as_ref(), Some(&id), "the rollback store read");
        assert_eq!(during, Some([false, false]), "with no side file");
        assert_eq!(sides(), [false, false], "and left none");
        assert_eq!(header(&path), [1, 1], "still in rollback mode");

        on_inspected();
        let opens = read_only_opens_on_this_thread();
        assert!(matches!(
            Store::open_read_only_unless_idle(&path).unwrap(),
            ReadOnlyOpen::Idle
        ));
        assert_eq!(
            switched.take(),
            Some(false),
            "the switch waited on the lock"
        );
        assert_eq!(read_only_opens_on_this_thread(), opens, "no handle given");
        assert_eq!(sides(), [false, false]);

        // With no read running, the writer switches it, and its close
        // leaves an idle WAL, read as one.
        assert!(switch(), "nothing holds the store now");
        assert_eq!(header(&path), [2, 2]);
        assert_eq!(sides(), [false, false], "the writer's close removed them");
        let read = Store::with_read_only(&path, |store| store.store_id()).unwrap();
        assert_eq!(read, Some(id));
        assert_eq!(sides(), [false, false]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A probe holding its SHARED lock asks SQLite
    /// for no other lock. A `-journal` beside a rollback-mode store, a
    /// writer's mid transaction or an empty one left behind, is told apart
    /// on the probe's own handle, and the store reads: the only lock taken
    /// is the probe's own.
    #[test]
    fn a_probe_takes_no_second_lock_for_a_journal_beside_a_rollback_store() {
        use crate::idle_look::trace;
        let dir = scratch("b3-one-lock");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let journal = dir.join("coord.sqlite-journal");
        let id = Store::open(&path, 1000).unwrap().store_id().unwrap();
        let writer = Connection::open(&path).unwrap();
        let mode: String = writer
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        writer
            .execute_batch(
                "BEGIN IMMEDIATE; INSERT INTO meta (key, value) VALUES ('b3-one-lock', '1');",
            )
            .unwrap();
        assert!(journal.exists(), "the writer's journal");
        let (read, locks) = trace::locks(|| Store::with_read_only(&path, |store| store.store_id()));
        assert_eq!(read.unwrap(), Some(id.clone()), "read beside the writer");
        assert_eq!(
            locks,
            [rusqlite::ffi::SQLITE_LOCK_SHARED],
            "the probe's lock only"
        );
        writer.execute_batch("COMMIT;").unwrap();
        drop(writer);
        assert!(!journal.exists(), "the commit removed it");

        std::fs::write(&journal, b"").unwrap();
        let (read, locks) = trace::locks(|| Store::with_read_only(&path, |store| store.store_id()));
        assert_eq!(read.unwrap(), Some(id), "an empty journal isn't hot");
        assert_eq!(
            locks,
            [rusqlite::ffi::SQLITE_LOCK_SHARED],
            "the probe's lock only"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A writer waking an idle store during a scoped
    /// read discards that read, and the retry reads the live store,
    /// committed change included.
    #[test]
    fn a_scoped_read_a_writer_wakes_reads_again_and_sees_its_commit() {
        let dir = scratch("b3-woken");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open(&path, 1000).unwrap());
        let mut writer = None;
        let mut attempts = 0;
        let found = Store::with_read_only(&path, |store| {
            attempts += 1;
            let seen: i64 = store.conn.query_row(
                "SELECT count(*) FROM meta WHERE key = 'b3-woken'",
                [],
                |r| r.get(0),
            )?;
            if writer.is_none() {
                let conn = Connection::open(&path)?;
                conn.execute("INSERT INTO meta (key, value) VALUES ('b3-woken', '1')", [])?;
                writer = Some(conn);
            }
            Ok(seen)
        })
        .unwrap();
        assert_eq!(attempts, 2, "the woken read was read again");
        assert_eq!(found, Some(1), "on the live store, with the commit");
        drop(writer);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn shared_store_opens_never_use_an_immutable_pager() {
        let implementation = include_str!("store.rs")
            .split("mod tests {")
            .next()
            .unwrap();
        for forbidden in [concat!("immutable", "=1"), concat!("open_", "immutable")] {
            assert!(!implementation.contains(forbidden));
            assert!(!include_str!("store/strict_read.rs").contains(forbidden));
        }
    }

    /// The last writer closing the store between a strict read's check of
    /// its side files and its open deletes both. The read-only -shm can't
    /// be made, so the read is refused; a -wal SQLite made first is
    /// reported, not undone (KM1b D3); the store's bytes stay as they were.
    #[test]
    fn a_side_file_gone_after_the_strict_check_is_refused_and_not_made() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-ro-window-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let held = Store::open(&path, 1000).unwrap();
        forbid_store_writes();
        // The writer's close folds its WAL in and deletes both side files,
        // after the check found them: the read-only -shm can't be made, so
        // the read is refused as one that finds them missing, and nothing is
        // created or changed.
        let closed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (seen, at) = (closed.clone(), path.clone());
        BETWEEN_CHECK_AND_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                drop(held);
                *seen.borrow_mut() = std::fs::read(&at).unwrap();
            }));
        });
        let e = Store::open_read_only(&path).unwrap_err();
        assert!(matches!(e, StoreError::ReadWouldCreate("-shm")), "{e}");
        assert!(!side_path(&path, "-shm").exists(), "-shm was made");
        // SQLite's WAL open, before the -shm's, may still make the -wal:
        // reported, as that window always was.
        let made = take_side_files_created();
        assert!(
            made.iter().all(|(p, end)| *p == path && *end == "-wal"),
            "{made:?}"
        );
        assert_eq!(
            side_path(&path, "-wal").exists(),
            !made.is_empty(),
            "a made -wal is reported"
        );
        assert!(!closed.borrow().is_empty(), "the hook ran");
        assert!(
            *closed.borrow() == std::fs::read(&path).unwrap(),
            "store bytes unchanged"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A host that reads a store under a scoped write ban (a read-only
    /// graph's call) and writes it (a write graph's call) in one process, on
    /// two threads, while another process holds the store open so its side
    /// files stay. The scoped read, opened first, keeps SQLite's normal -shm
    /// mapping, so the writer still opens and writes, and the read isn't
    /// refused.
    #[test]
    fn a_scoped_strict_read_and_a_writer_share_one_process() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-ro-shared-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open(&path, 1000).unwrap());
        let marker = dir.join("held");
        let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::store_holder_process",
                "--test-threads=1",
            ])
            .env("MDKG_TEST_HOLD_STORE", &path)
            .env("MDKG_TEST_HOLD_MARKER", &marker)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the holder never held"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let (opened_tx, opened_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let at = path.clone();
        let reader = std::thread::spawn(move || {
            let (read, _) = without_store_writes(|| Store::open_read_only(&at));
            let read = read
                .expect("the strict read isn't refused")
                .expect("a store");
            read.data_version().expect("reads");
            opened_tx.send(()).unwrap();
            done_rx.recv().unwrap();
            read.data_version().expect("reads after the commit");
        });
        opened_rx.recv().unwrap();
        let mut writer = Store::open(&path, 1000).expect("the writer opens");
        writer.checkpoint().expect("the writer writes");
        done_tx.send(()).unwrap();
        reader.join().unwrap();
        drop(writer);
        drop(holder.stdin.take());
        holder.wait().ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// [`a_scoped_strict_read_and_a_writer_share_one_process`]'s other
    /// process: with `MDKG_TEST_HOLD_STORE` set, holds that store open,
    /// writes `MDKG_TEST_HOLD_MARKER`, and waits for its input to close.
    #[test]
    fn store_holder_process() {
        use std::io::Read as _;
        let Some(store) = std::env::var_os("MDKG_TEST_HOLD_STORE") else {
            return;
        };
        let held = Connection::open(&store).unwrap();
        held.query_row("SELECT COUNT(*) FROM sqlite_master", [], |_| Ok(()))
            .unwrap();
        std::fs::write(std::env::var_os("MDKG_TEST_HOLD_MARKER").unwrap(), "held").unwrap();
        std::io::stdin().read_to_end(&mut Vec::new()).ok();
        drop(held);
    }

    /// The side files a scoped read-only run records are handed to that
    /// run alone: what the thread had recorded before stays for its own
    /// taker, and the next scoped run starts empty, so one graph's
    /// warning never reaches another graph's call.
    #[test]
    fn a_scoped_read_only_run_returns_only_its_own_side_files() {
        let (a, b) = (
            PathBuf::from("a/coord.sqlite"),
            PathBuf::from("b/coord.sqlite"),
        );
        assert_eq!(take_side_files_created(), vec![]);
        note_side_file_created(&a, "-wal");
        let ((), first) = without_store_writes(|| {
            assert!(store_writes_forbidden(), "the scope forbids writes");
            note_side_file_created(&b, "-shm");
        });
        assert_eq!(first, vec![(b.clone(), "-shm")], "only the scope's own");
        let ((), second) = without_store_writes(|| ());
        assert_eq!(second, vec![], "the next scope starts empty");
        assert_eq!(
            take_side_files_created(),
            vec![(a.clone(), "-wal")],
            "the earlier record is left for its taker"
        );

        // A panic in the scope keeps both records instead of losing one.
        note_side_file_created(&a, "-wal");
        let panicked = std::panic::catch_unwind(|| {
            without_store_writes(|| {
                note_side_file_created(&b, "-shm");
                panic!("the scope's work failed");
            })
        });
        assert!(panicked.is_err());
        assert!(
            !WRITES_FORBIDDEN_IN_SCOPE.with(|scope| scope.get()),
            "scope ended"
        );
        assert_eq!(take_side_files_created(), vec![(a, "-wal"), (b, "-shm")]);
    }

    /// KM1b R4: a writer in another process commits while this process,
    /// with writes forbidden, reads the store over and over. The writer
    /// never waits (no busy timeout, so a lock the reader held would fail
    /// its commit), each read sees a whole commit, the reads see the
    /// commits arrive in order, and the last read sees every one.
    #[test]
    fn a_writer_process_commits_while_a_read_only_reader_reads() {
        const CHILD: &str = "MDKG_TEST_LIVE_WRITER_STORE";
        const COMMITS: i64 = 10;
        if let Some(path) = std::env::var_os(CHILD) {
            let mut writer = Store::open(Path::new(&path), 1000).unwrap();
            writer.conn.busy_timeout(Duration::ZERO).unwrap();
            for n in 0..COMMITS {
                writer
                    .execute(&Command::Register {
                        leaf: Scope::new(format!("leaf-{n}")),
                        content: format!("{n}"),
                    })
                    .unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
        }
        let dir = std::env::temp_dir().join(format!("mdkg-ro-live-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        // The store as a live one is: a long-lived connection holds it.
        let held = Store::open(&path, 1000).unwrap();
        let start = load(&held.conn, 1000).unwrap().0;
        forbid_store_writes();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, &path)
            .args([
                "--exact",
                "store::tests::a_writer_process_commits_while_a_read_only_reader_reads",
                "--test-threads=1",
            ])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let read = || {
            let reader = Store::open_read_only(&path).unwrap().expect("a store");
            let tx = reader.conn.unchecked_transaction().unwrap();
            let (seq, state) = load(&tx, reader.ttl).unwrap();
            let leaves = i64::try_from(state.leaves().len()).unwrap();
            assert_eq!(leaves, seq - start, "a whole commit at {seq}");
            (seq, leaves)
        };
        let mut seen = vec![read()];
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            seen.push(read());
        };
        assert!(status.success(), "the writer never failed or waited");
        let last = read();
        assert_eq!(last.0, start + COMMITS, "the last read sees every commit");
        seen.push(last);
        assert!(
            seen.windows(2).all(|w| w[0] <= w[1]),
            "the commits arrive in order: {seen:?}"
        );
        let mut distinct = seen.iter().map(|(seq, _)| *seq).collect::<Vec<_>>();
        distinct.dedup();
        assert!(distinct.len() > 2, "reads ran while it wrote: {distinct:?}");
        assert_eq!(take_side_files_created(), vec![]);
        drop(held);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_only_zero_byte_store_preserves_every_sidecar() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-empty-sidecars-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        std::fs::write(&path, b"").unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            std::fs::write(dir.join(format!("coord.sqlite{suffix}")), suffix).unwrap();
        }
        let snapshot = || {
            std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name(), std::fs::read(entry.path()).unwrap())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = snapshot();
        assert!(Store::open_read_only(&path).unwrap().is_none());
        assert!(Store::open_raw_read_only(&path).unwrap().is_none());
        assert!(stored_label(&path).unwrap().is_none());
        assert!(open_durable(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).is_err());
        assert!(
            crate::mail::read_decisions(&path, 0, 10, &[])
                .unwrap()
                .is_empty()
        );
        assert_eq!(snapshot(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_only_empty_creation_artifacts_are_absent_without_writes() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-empty-create-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        for header in [false, true] {
            drop(Connection::open(&path).unwrap());
            if header {
                let conn = Connection::open(&path).unwrap();
                conn.pragma_update(None, "journal_mode", "WAL").unwrap();
                drop(conn);
            }
            let bytes = std::fs::read(&path).unwrap();
            assert!(Store::open_read_only(&path).unwrap().is_none());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            drop(Store::open_with(&path, 100, Upgrade::Refuse).unwrap());
            assert!(Store::open_read_only(&path).unwrap().is_some());
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_creation_survives_sigkill_and_keeps_private_modes() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::process::ExitStatusExt;
        use std::process::Command as ProcessCommand;
        use std::time::Instant;

        const CHILD: &str = "MDKG_TEST_STORE_CREATION_CHILD";
        const PHASE: &str = "MDKG_TEST_STORE_CREATION_PHASE";
        const PHASES: [(&str, bool); 9] = [
            ("creation_file", false),
            ("creation_opened", false),
            ("creation_schema", false),
            ("before_commit", false),
            ("after_commit", false),
            ("creation_published", true),
            ("creation_wal", true),
            ("copy_open", true),
            ("creation_complete", true),
        ];
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(dir);
            let phase = std::env::var(PHASE).unwrap();
            let phase = PHASES.iter().find(|(name, _)| *name == phase).unwrap().0;
            PAUSE_CREATION.with(|hook| *hook.borrow_mut() = Some((phase, dir.join("ready"))));
            let _store =
                Store::open_with(&dir.join(".git/mdkg/coord.sqlite"), 100, Upgrade::Refuse)
                    .unwrap();
            let path = dir.join(".git/mdkg/legacy.sqlite");
            schema_3_at(&path);
            let upgraded = Store::open_with(&path, 1_000, Upgrade::Allow).unwrap();
            let copy = snapshot(&path, "manual").unwrap();
            for file in [upgraded.backup().unwrap(), &copy] {
                assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
            }
            injected("creation_complete").unwrap();
            panic!("creation checkpoint was not reached");
        }

        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        for (phase, published) in PHASES {
            let dir = std::env::temp_dir()
                .join(format!("mdkg-create-kill-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join(".git/mdkg/coord.sqlite");
            let ready = dir.join("ready");
            let mut child = Child(
                ProcessCommand::new("/bin/sh")
                    .args(["-c", "umask 022; exec \"$@\"", "store-create-test"])
                    .arg(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "store::tests::first_creation_survives_sigkill_and_keeps_private_modes",
                        "--test-threads=1",
                    ])
                    .env(CHILD, &dir)
                    .env(PHASE, phase)
                    .spawn()
                    .unwrap(),
            );
            let deadline = Instant::now() + Duration::from_secs(15);
            while !ready.exists() {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "child exited before {phase}"
                );
                assert!(Instant::now() < deadline, "creation did not reach {phase}");
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut saw_partial = false;
            for entry in std::fs::read_dir(path.parent().unwrap()).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                saw_partial |= name.to_string_lossy().contains(".sqlite.partial-");
                let metadata = entry.metadata().unwrap();
                if metadata.is_dir() {
                    assert_eq!(metadata.mode() & 0o777, 0o700, "{phase}");
                    for child in std::fs::read_dir(entry.path()).unwrap() {
                        let mode = child.unwrap().metadata().unwrap().mode();
                        assert_eq!(mode & 0o777, 0o600, "{phase}");
                    }
                } else {
                    assert_eq!(metadata.mode() & 0o777, 0o600, "{phase}");
                }
            }
            assert_eq!(saw_partial, phase == "copy_open");
            child.0.kill().unwrap();
            assert_eq!(child.0.wait().unwrap().signal(), Some(9));
            assert_eq!(path.exists(), published, "{phase}");
            let before = std::fs::read(&path).ok();
            assert_eq!(
                Store::open_read_only(&path).unwrap().is_some(),
                published,
                "{phase}"
            );
            assert_eq!(std::fs::read(&path).ok(), before, "read modified {phase}");
            let mut store = Store::open_with(&path, 100, Upgrade::Refuse).unwrap();
            store
                .execute(&Command::Register {
                    leaf: Scope::new("work/a"),
                    content: "work/a@0".into(),
                })
                .unwrap();
            let identity = store.store_id().unwrap();
            drop(store);
            let contents = content(&path);
            let store = Store::open_with(&path, 999, Upgrade::Refuse).unwrap();
            assert_eq!(store.ttl(), 100);
            assert_eq!(store.store_id().unwrap(), identity);
            drop(store);
            assert_eq!(content(&path), contents);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn concurrent_first_creators_publish_one_identity_and_keep_existing_data() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-create-race-{}", mdkg_format::Uuid7::now()));
        let path = dir.join("coord.sqlite");
        let barrier = std::sync::Barrier::new(2);
        let identities = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let mut store = Store::open_with(&path, 100, Upgrade::Refuse).unwrap();
                        store
                            .execute(&Command::Register {
                                leaf: Scope::new("work/a"),
                                content: "work/a@0".into(),
                            })
                            .unwrap();
                        store.store_id().unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(identities[0], identities[1]);
        let before = content(&path);
        assert!(Store::open_read_only(&path).unwrap().is_some());
        drop(Store::open_with(&path, 100, Upgrade::Refuse).unwrap());
        assert_eq!(content(&path), before);
        assert!(std::fs::read_dir(&dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".mdkg-store-")
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_only_nonempty_unknown_schemas_are_not_hidden_as_absent() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-unknown-create-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE foreign_data(value TEXT); INSERT INTO foreign_data VALUES ('preserve');",
        )
        .unwrap();
        drop(conn);
        let bytes = std::fs::read(&path).unwrap();
        assert!(Store::open_read_only(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writers_refuse_unknown_nonempty_schemas_without_changing_any_files() {
        for upgrade in [Upgrade::Allow, Upgrade::Refuse] {
            for marker in ["no_meta", "missing", "1", "2", "3", "4"] {
                let dir = std::env::temp_dir()
                    .join(format!("mdkg-foreign-writer-{}", mdkg_format::Uuid7::now()));
                std::fs::create_dir(&dir).unwrap();
                let path = dir.join("coord.sqlite");
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(
                    "CREATE TABLE foreign_data(value TEXT); \
                     INSERT INTO foreign_data VALUES ('preserve'); \
                     CREATE UNIQUE INDEX entries_request ON foreign_data(value);",
                )
                .unwrap();
                if marker != "no_meta" {
                    conn.execute_batch(
                        "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
                    )
                    .unwrap();
                    if marker != "missing" {
                        conn.execute("INSERT INTO meta VALUES('schema',?1)", [marker])
                            .unwrap();
                        conn.execute_batch(
                            "INSERT INTO meta VALUES('msg_schema','5'),('ttl','100');",
                        )
                        .unwrap();
                    }
                }
                drop(conn);
                let before = std::fs::read(&path).unwrap();
                let error = Store::open_with(&path, 100, upgrade).unwrap_err();
                assert!(matches!(error, StoreError::BadMeta(_)), "{error}");
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
                let conn =
                    Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
                assert!(
                    conn.prepare("SELECT 1 FROM sqlite_master WHERE name='entries_request'")
                        .unwrap()
                        .exists([])
                        .unwrap()
                );
                assert_eq!(
                    conn.query_row("SELECT value FROM foreign_data", [], |r| r
                        .get::<_, String>(0))
                        .unwrap(),
                    "preserve"
                );
                drop(conn);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[test]
    fn read_only_hot_rollback_preserves_data_and_explains_writer_recovery() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-read-recovery-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.sqlite");
        let crashed = dir.join("crashed.sqlite");
        let mut store = Store::open_with(&source, 100, Upgrade::Refuse).unwrap();
        store
            .execute(&Command::Register {
                leaf: Scope::new("work/a"),
                content: "work/a@0".into(),
            })
            .unwrap();
        drop(store);
        let committed = content(&source);
        std::fs::copy(&source, &crashed).unwrap();
        let mut events =
            crate::events::Reader::open(&crashed, "0192f3a4-0000-7000-8000-000000000c01", None)
                .unwrap();
        let writer = Connection::open(&source).unwrap();
        writer
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        writer
            .execute_batch("PRAGMA cache_size=1; BEGIN IMMEDIATE;")
            .unwrap();
        for seq in 0..200 {
            writer
                .execute(
                    "INSERT INTO events(seq,event) VALUES (?1,?2)",
                    params![seq, "x".repeat(4000)],
                )
                .unwrap();
        }
        for end in ["-wal", "-shm"] {
            let side = side_path(&crashed, end);
            assert!(!side.exists(), "the event reader created {end}");
            std::fs::write(side, []).unwrap();
        }
        std::fs::copy(&source, &crashed).unwrap();
        let journal = dir.join("crashed.sqlite-journal");
        std::fs::copy(dir.join("source.sqlite-journal"), &journal).unwrap();
        writer.execute_batch("ROLLBACK;").unwrap();
        drop(writer);
        let before = std::fs::read(&crashed).unwrap();
        let rollback = std::fs::read(&journal).unwrap();
        // Readers and writers refuse the stray pair before inspecting
        // the journal. Moving the pair aside exposes the hot journal.
        assert!(matches!(
            Store::open_read_only(&crashed),
            Err(StoreError::StrayWalPair)
        ));
        assert!(matches!(
            Store::open_with(&crashed, 100, Upgrade::Refuse),
            Err(StoreError::StrayWalPair)
        ));
        assert_eq!(std::fs::read(&crashed).unwrap(), before);
        assert_eq!(std::fs::read(&journal).unwrap(), rollback);
        for end in ["-wal", "-shm"] {
            std::fs::remove_file(side_path(&crashed, end)).unwrap();
        }
        let error = Store::open_read_only(&crashed).unwrap_err();
        assert!(
            matches!(error, StoreError::ReadRecoveryRequired(_)),
            "{error}"
        );
        // Store errors name no command; the CLI's hint does.
        assert!(!error.to_string().contains("msg inbox"), "{error}");
        assert!(matches!(
            crate::events::head(&crashed).unwrap_err(),
            StoreError::ReadRecoveryRequired(_)
        ));
        for error in [
            crate::events::Reader::open(&crashed, "0192f3a4-0000-7000-8000-000000000c01", None)
                .unwrap_err(),
            events.poll(1).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                crate::events::ReadError::Store(StoreError::ReadRecoveryRequired(_))
            ));
        }
        assert_eq!(std::fs::read(&crashed).unwrap(), before);
        assert_eq!(std::fs::read(&journal).unwrap(), rollback);
        drop(Store::open_with(&crashed, 100, Upgrade::Refuse).unwrap());
        assert_eq!(content(&crashed), committed);
        assert!(Store::open_read_only(&crashed).unwrap().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A graph's open checks on one connection answer as the three reads
    /// they replace did: the refusal of a store this build doesn't read
    /// first, then the label and upgrade, then open_read_only's refusal for
    /// a store that needs no upgrade. Each refusal is the same error.
    #[test]
    fn check_on_open_answers_as_probe_label_and_read_only_open_did() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-check-on-open-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let nothing = OpenCheck {
            label: None,
            upgrade: None,
            checked: None,
        };
        assert_eq!(check_on_open(&path).unwrap(), nothing);
        assert!(!path.exists(), "a missing store stays missing");

        drop(Store::open_with(&path, 1_000, Upgrade::Allow).unwrap());
        assert_eq!(
            check_on_open(&path).unwrap(),
            OpenCheck {
                label: stored_label(&path).unwrap(),
                upgrade: None,
                checked: crate::activity::identity_at(&path)
                    .unwrap()
                    .map(CheckedStore),
            }
        );
        assert_eq!(check_on_open(&path).unwrap().label, Some(build_label()));
        assert!(Store::open_read_only(&path).unwrap().is_some());

        let set = |key: &str, value: &str| {
            let conn = Connection::open(&path).unwrap();
            let old: String = conn
                .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .unwrap();
            conn.execute("UPDATE meta SET value = ?1 WHERE key = ?2", [value, key])
                .unwrap();
            old
        };
        // A newer store, and newer mail tables: the newer-version refusal.
        for (key, ours) in [
            ("schema", SCHEMA_VERSION),
            ("msg_schema", crate::mail::MAIL_SCHEMA_VERSION),
        ] {
            let old = set(key, "99");
            let before = std::fs::read(&path).unwrap();
            assert_eq!(
                check_on_open(&path).unwrap_err().to_string(),
                schema_error(key, "99", ours).to_string(),
                "{key}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before, "{key}");
            set(key, &old);
        }
        // A current store with a bad ttl: open_read_only's refusal.
        let old = set("ttl", "soon");
        assert_eq!(
            check_on_open(&path).unwrap_err().to_string(),
            Store::open_read_only(&path)
                .map(drop)
                .unwrap_err()
                .to_string()
        );
        set("ttl", &old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stored_label_reads_a_store_without_writing_it() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-stored-label-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        assert_eq!(stored_label(&path).unwrap(), None);
        assert!(!path.exists(), "a missing store stays missing");
        drop(Store::open_with(&path, 1_000, Upgrade::Allow).unwrap());
        assert_eq!(stored_label(&path).unwrap(), Some(build_label()));
        // A newer build's versions read as they are, for a supervisor to see
        // that the store moved under it.
        let conn = Connection::open(&path).unwrap();
        conn.execute("UPDATE meta SET value = '99' WHERE key = 'schema'", [])
            .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            stored_label(&path).unwrap(),
            Some(format!("99+msg{}", crate::mail::MAIL_SCHEMA_VERSION))
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn activity_snapshot_keeps_one_view_while_a_wal_writer_commits() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-activity-wal-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let store = Store::open_with(&path, 1_000, Upgrade::Allow).unwrap();
        let mut other = Store::open_with(&path, 1_000, Upgrade::Refuse).unwrap();
        let before = store.activity_cursor().unwrap();
        let facts = store
            .activity_since_with(&before, "alice", 1, || {
                assert!(matches!(
                    other
                        .execute(&Command::Claim {
                            owner: "alice".into(),
                            scope: Scope::new("a"),
                            mode: mdkg_coord::Mode::Exclusive,
                            now: 0,
                            request: None,
                            node: None,
                            branch: None,
                        })
                        .unwrap(),
                    Outcome::Lease { .. }
                ));
            })
            .unwrap();
        assert_eq!(facts.through, before);
        assert!(facts.claims.is_empty() && facts.leases.is_empty());
        let next = store.activity_since(&before, "alice", 1).unwrap();
        assert_eq!(next.claims.len(), 1);
        assert_eq!(next.leases.len(), 1);
        drop(other);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every table's rows, for comparing a store's content.
    fn content(path: &Path) -> Vec<String> {
        let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let tables: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut out = Vec::new();
        for t in tables {
            let mut stmt = c.prepare(&format!("SELECT * FROM {t}")).unwrap();
            let n = stmt.column_count();
            let rows = stmt
                .query_map([], |r| {
                    let cells: Vec<String> = (0..n)
                        .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                        .collect();
                    Ok(format!("{t}: {}", cells.join(" | ")))
                })
                .unwrap();
            for row in rows {
                out.push(row.unwrap());
            }
        }
        out
    }

    /// An in-process call's policy holds for every open on its thread that
    /// names none ([`Store::open`], [`Store::open_for_repo`]), whatever the
    /// process's is, nested calls included, and is restored after, a panic
    /// included; another thread keeps the process's. An older store under a
    /// refusing call's policy is untouched.
    #[test]
    fn a_call_s_upgrade_policy_holds_on_its_thread_and_is_restored_after() {
        let process = Upgrade::for_this_process();
        assert_eq!(Upgrade::in_force(), process);
        with_store_upgrade(Upgrade::Allow, || {
            assert_eq!(Upgrade::in_force(), Upgrade::Allow);
            with_store_upgrade(Upgrade::Held, || {
                assert_eq!(Upgrade::in_force(), Upgrade::Held);
            });
            assert_eq!(Upgrade::in_force(), Upgrade::Allow);
            let elsewhere = std::thread::spawn(Upgrade::in_force).join().unwrap();
            assert_eq!(elsewhere, process, "work handed to another thread");
        });
        assert_eq!(Upgrade::in_force(), process);
        let panicked = std::panic::catch_unwind(|| {
            with_store_upgrade(Upgrade::Allow, || panic!("in the call"));
        });
        assert!(panicked.is_err());
        assert_eq!(Upgrade::in_force(), process, "restored after a panic");

        let dir = std::env::temp_dir().join(format!(
            "mdkg-in-force-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
            .unwrap();
        let before = content(&path);
        // The call's own cause, never the process's (a test build refuses
        // as `UpgradeRefused`).
        let held = with_store_upgrade(Upgrade::Held, || Store::open(&path, 100));
        assert!(
            matches!(held, Err(StoreError::UpgradeHeld { .. })),
            "{held:?}"
        );
        assert_eq!(content(&path), before, "untouched");
        // A call that allows it upgrades, through the same opener.
        drop(with_store_upgrade(Upgrade::Allow, || Store::open(&path, 100)).unwrap());
        assert_ne!(content(&path), before, "upgraded");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The refusal's cause is the policy the caller passed, never inferred
    /// from the process. An explicit [`Upgrade::Refuse`] is
    /// [`StoreError::UpgradeRefused`] and only [`Upgrade::Held`] is
    /// [`StoreError::UpgradeHeld`], at the first check and under the write
    /// lock (a restore swapping an older store in between); neither changes
    /// the store.
    #[test]
    fn only_a_held_policy_reports_the_switch_and_no_refusal_changes_the_store() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-held-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
            .unwrap();
        let before = content(&path);
        let refused = Store::open_with(&path, 100, Upgrade::Refuse);
        assert!(
            matches!(refused, Err(StoreError::UpgradeRefused { .. })),
            "{refused:?}"
        );
        let held = Store::open_with(&path, 100, Upgrade::Held);
        assert!(
            matches!(held, Err(StoreError::UpgradeHeld { .. })),
            "{held:?}"
        );
        assert_eq!(content(&path), before, "untouched");

        // Under the write lock: a current store, an older one restored in
        // after the first check.
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        {
            let c = Connection::open(&path).unwrap();
            let _: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
        }
        let mut restored = None;
        let held = Store::open_between(&path, 100, Upgrade::Held, None, || {
            let c = Connection::open(&path).unwrap();
            c.execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
                .unwrap();
            drop(c);
            restored = Some(content(&path));
        });
        assert!(
            matches!(held, Err(StoreError::UpgradeHeld { .. })),
            "{held:?}"
        );
        assert_eq!(Some(content(&path)), restored, "untouched");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A restore that swaps an older store in after the first check is caught
    /// under the write lock, and the refusal leaves the restored store's
    /// content as the restore left it.
    #[test]
    fn a_restore_racing_the_open_is_refused_and_left_alone() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-race-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        // In WAL mode the open already keeps a restore out by now.
        let opened = Store::open_between(&path, 100, Upgrade::Refuse, None, || {
            let c = Connection::open(&path).unwrap();
            c.busy_timeout(std::time::Duration::ZERO).unwrap();
            assert!(
                c.query_row("PRAGMA journal_mode = DELETE", [], |r| r
                    .get::<_, String>(0))
                    .is_err()
            );
        });
        drop(opened.unwrap());
        // In rollback mode (an undone restore leaves it so) one can land.
        {
            let c = Connection::open(&path).unwrap();
            let _: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
        }
        let mut restored = None;
        let opened = Store::open_between(&path, 100, Upgrade::Refuse, None, || {
            let c = Connection::open(&path).unwrap();
            let mode: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
            c.execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
                .unwrap();
            c.execute("DELETE FROM meta WHERE key = 'store_id'", [])
                .unwrap();
            drop(c);
            restored = Some(content(&path));
        });
        assert!(
            matches!(opened, Err(StoreError::UpgradeRefused { .. })),
            "{opened:?}"
        );
        assert_eq!(Some(content(&path)), restored, "untouched");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An open after a graph's open check found the store current skips
    /// its own first upgrade check while the store is still that file,
    /// and gets it when the file was replaced since, or when the check
    /// found an upgrade to make (then nothing is checked).
    #[test]
    fn a_checked_open_skips_the_first_upgrade_check_only_for_the_checked_file() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-checked-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let probes = || PROBES.with(std::cell::Cell::get);
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());

        // The checked file: no first check.
        let found = check_on_open(&path).unwrap();
        assert!(found.checked.is_some() && found.upgrade.is_none());
        let before = probes();
        drop(Store::open_checked(&path, 100, Upgrade::Refuse, found.checked).unwrap());
        assert_eq!(probes(), before, "skipped");
        // No check: the first check runs, as open_with's does.
        drop(Store::open_checked(&path, 100, Upgrade::Refuse, None).unwrap());
        assert_eq!(probes(), before + 1, "checked");

        // Replaced since the check (a restore that renames a copy in): the
        // first check runs and refuses the older copy untouched.
        let found = check_on_open(&path).unwrap();
        let copy = dir.join("copy.sqlite");
        std::fs::copy(&path, &copy).unwrap();
        {
            let c = Connection::open(&copy).unwrap();
            let _: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
            c.execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
                .unwrap();
        }
        std::fs::rename(&copy, &path).unwrap();
        let restored = content(&path);
        let before = probes();
        let opened = Store::open_checked(&path, 100, Upgrade::Refuse, found.checked);
        assert!(
            matches!(opened, Err(StoreError::UpgradeRefused { .. })),
            "{opened:?}"
        );
        assert_eq!(probes(), before + 1, "checked, the file changed");
        assert_eq!(content(&path), restored, "untouched");

        // A store that needs an upgrade is never found current.
        let found = check_on_open(&path).unwrap();
        assert!(found.upgrade.is_some());
        assert_eq!(found.checked, None);
        let before = probes();
        let opened = Store::open_checked(&path, 100, Upgrade::Refuse, found.checked);
        assert!(
            matches!(opened, Err(StoreError::UpgradeRefused { .. })),
            "{opened:?}"
        );
        assert_eq!(probes(), before + 1, "checked, an upgrade was found");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The window the skip leaves. A store restored in place (the same
    /// file) after the open check found it current is left in rollback
    /// mode by the restore: the first upgrade check runs, and refuses it
    /// before its journal mode or content changes. One changed in place
    /// while still in WAL mode skips that check and is refused under the
    /// write lock, with nothing changed either: the move to WAL is a no-op.
    #[test]
    fn a_checked_open_still_refuses_a_store_changed_in_place_since() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-checked-in-place-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let probes = || PROBES.with(std::cell::Cell::get);
        let older = |c: &Connection| {
            c.execute("UPDATE meta SET value = '1' WHERE key = 'schema'", [])
                .unwrap();
            c.execute("DELETE FROM meta WHERE key = 'store_id'", [])
                .unwrap();
        };
        let header = |path: &Path| std::fs::read(path).unwrap()[18..20].to_vec();

        // Restored in place, in rollback mode.
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        let found = check_on_open(&path).unwrap();
        assert!(found.checked.is_some());
        assert_eq!(header(&path), [2, 2], "found in WAL mode");
        {
            let c = Connection::open(&path).unwrap();
            let _: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
            older(&c);
        }
        let restored = (content(&path), std::fs::read(&path).unwrap());
        assert_eq!(header(&path), [1, 1], "rollback mode");
        let before = probes();
        let opened = Store::open_checked(&path, 100, Upgrade::Refuse, found.checked);
        assert!(
            matches!(opened, Err(StoreError::UpgradeRefused { .. })),
            "{opened:?}"
        );
        assert_eq!(probes(), before + 1, "checked, not in WAL mode");
        assert_eq!(
            (content(&path), std::fs::read(&path).unwrap()),
            restored,
            "untouched, journal mode included"
        );
        std::fs::remove_dir_all(&dir).ok();

        // Changed in place in WAL mode.
        std::fs::create_dir_all(&dir).unwrap();
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        let found = check_on_open(&path).unwrap();
        assert!(found.checked.is_some());
        let c = Connection::open(&path).unwrap();
        older(&c);
        let changed = content(&path);
        let before = probes();
        let opened = Store::open_checked(&path, 100, Upgrade::Refuse, found.checked);
        assert!(
            matches!(opened, Err(StoreError::UpgradeRefused { .. })),
            "{opened:?}"
        );
        assert_eq!(probes(), before, "skipped");
        drop(c);
        assert_eq!(content(&path), changed, "untouched");
        assert_eq!(header(&path), [2, 2], "still WAL");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// While a refusing process has the store open, a restore can't replace
    /// it, even when the store was in rollback mode (an undone restore leaves
    /// it so).
    #[test]
    fn an_open_store_keeps_a_restore_out() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-held-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let copy = back_up(&reader, &path, "now", "test").unwrap();
        drop(reader);
        {
            let c = Connection::open(&path).unwrap();
            let _: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
        }
        let held = Store::open_with(&path, 100, Upgrade::Refuse).unwrap();
        assert!(matches!(restore(&path, &copy), Err(StoreError::Restore(_))));
        drop(held);
        restore(&path, &copy).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// One crash in rollback mode leaves a hot journal; a refusing process
    /// rolls it back (the store's last committed state) and opens a store at
    /// this schema.
    #[test]
    fn a_hot_journal_doesnt_lock_out_a_refusing_process() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-hot-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let mut store = Store::open_with(&path, 100, Upgrade::Allow).unwrap();
        store
            .execute(&Command::Register {
                leaf: Scope::new("w/a"),
                content: "w/a@0".into(),
            })
            .unwrap();
        drop(store);
        let committed = content(&path);
        // A writer in rollback mode spills a big change to the file and
        // "crashes": the files are copied while its transaction is open.
        let crashed = dir.join("crashed.sqlite");
        {
            let c = Connection::open(&path).unwrap();
            let _: String = c
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
            c.execute_batch("PRAGMA cache_size = 1; BEGIN IMMEDIATE;")
                .unwrap();
            let big = "x".repeat(4000);
            for i in 0..200 {
                c.execute(
                    "INSERT INTO events (seq, event) VALUES (?1, ?2)",
                    params![i, big],
                )
                .unwrap();
            }
            std::fs::copy(&path, &crashed).unwrap();
            std::fs::copy(
                path.with_file_name("coord.sqlite-journal"),
                dir.join("crashed.sqlite-journal"),
            )
            .unwrap();
            c.execute_batch("ROLLBACK;").unwrap();
        }
        assert!(dir.join("crashed.sqlite-journal").exists());
        let store = Store::open_with(&crashed, 100, Upgrade::Refuse).expect("opens");
        drop(store);
        assert_eq!(
            content(&crashed),
            committed,
            "rolled back to the last commit"
        );
        assert_eq!(recovery_files(&dir), Vec::<String>::new());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A store at `dir/coord.sqlite` holding one lease, with `meta`'s key
    /// set to the value given (if any), left as a writer in rollback mode
    /// that spilled pages and crashed leaves it: the files are copied to
    /// `dir/crashed.sqlite` while its transaction is open. Returns the
    /// crashed store's path and its rows as last committed.
    fn crashed_store(dir: &Path, meta: Option<(&str, &str)>) -> (PathBuf, Vec<String>) {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("coord.sqlite");
        let mut store = Store::open_with(&path, 100, Upgrade::Allow).unwrap();
        store
            .execute(&Command::Register {
                leaf: Scope::new("w/a"),
                content: "w/a@0".into(),
            })
            .unwrap();
        drop(store);
        let c = Connection::open(&path).unwrap();
        if let Some((key, value)) = meta {
            c.execute(
                "UPDATE meta SET value = ?2 WHERE key = ?1",
                params![key, value],
            )
            .unwrap();
        }
        let _: String = c
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .unwrap();
        let committed = content(&path);
        let crashed = dir.join("crashed.sqlite");
        c.execute_batch("PRAGMA cache_size = 1; BEGIN IMMEDIATE;")
            .unwrap();
        let big = "x".repeat(4000);
        for i in 0..200 {
            c.execute(
                "INSERT INTO events (seq, event) VALUES (?1, ?2)",
                params![i, big],
            )
            .unwrap();
        }
        std::fs::copy(&path, &crashed).unwrap();
        std::fs::copy(
            path.with_file_name("coord.sqlite-journal"),
            dir.join("crashed.sqlite-journal"),
        )
        .unwrap();
        c.execute_batch("ROLLBACK;").unwrap();
        (crashed, committed)
    }

    /// The crashed store's file and journal, byte for byte.
    fn crashed_bytes(crashed: &Path) -> (Vec<u8>, Vec<u8>) {
        (
            std::fs::read(crashed).unwrap(),
            std::fs::read(side_path(crashed, "-journal")).unwrap(),
        )
    }

    /// The recovery copies (and their side files) in `dir`.
    fn recovery_files(dir: &Path) -> Vec<String> {
        let mut found: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".recover-"))
            .collect();
        found.sort();
        found
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    /// A hot journal hides the store's versions until something rolls it
    /// back. A writer's open reads them from a recovered copy first, so a
    /// newer store, or an older one it may not upgrade, is refused with
    /// the store and its journal as they were, and no copy left behind.
    #[test]
    fn a_hot_journal_on_a_store_this_build_refuses_is_left_untouched() {
        for (key, value, upgrade) in [
            ("schema", "99", Upgrade::Allow),
            ("schema", "99", Upgrade::Refuse),
            ("msg_schema", "99", Upgrade::Allow),
            ("schema", "4", Upgrade::Refuse),
            ("msg_schema", "2", Upgrade::Refuse),
        ] {
            let dir = scratch("hot-refused");
            let (crashed, _) = crashed_store(&dir, Some((key, value)));
            let before = crashed_bytes(&crashed);
            let error = Store::open_with(&crashed, 100, upgrade).unwrap_err();
            let expected = if value == "99" {
                matches!(error, StoreError::Schema(_))
            } else {
                matches!(error, StoreError::UpgradeRefused { .. })
            };
            assert!(expected, "{key}={value} {upgrade:?}: {error}");
            assert_eq!(crashed_bytes(&crashed), before, "{key}={value} untouched");
            assert_eq!(recovery_files(&dir), Vec::<String>::new());
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// A store in rollback mode (`journal_mode = DELETE`) with a `-wal`
    /// and `-shm` pair beside it that an open writer left, its `-wal`
    /// holding a frame of a row the store doesn't have: what a copy or a
    /// partial restore leaves. In its own scratch folder.
    fn stray_pair_store(tag: &str) -> (PathBuf, PathBuf) {
        let dir = scratch(tag);
        let path = dir.join("coord.sqlite");
        drop(Store::open(&path, 100).unwrap());
        let stale = |end: &str| dir.join(format!("stale{end}"));
        {
            // A pair with frames in it, as an open writer leaves it.
            let writer = Connection::open(&path).unwrap();
            writer
                .execute(
                    "INSERT INTO events (seq, event) VALUES (?1, ?2)",
                    params![1, "stale"],
                )
                .unwrap();
            for end in ["-wal", "-shm"] {
                std::fs::copy(side_path(&path, end), stale(end)).unwrap();
            }
        }
        let conn = Connection::open(&path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        conn.execute("DELETE FROM events WHERE seq = 1", [])
            .unwrap();
        drop(conn);
        for end in ["-wal", "-shm"] {
            std::fs::rename(stale(end), side_path(&path, end)).unwrap();
        }
        (dir, path)
    }

    /// Every file in `dir`, with its bytes.
    fn folder_bytes(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read(e.path()).unwrap(),
                )
            })
            .collect()
    }

    /// A strict read (`--read-only`, and a library host's
    /// [`without_store_writes`] scope, where `status --no-observe` reads)
    /// refuses a `-wal` and `-shm` pair beside a rollback-mode store, and a
    /// lone `-wal`, as the guarded read does: it never opens the store,
    /// which would read the `-wal`'s old row over it and make a `-shm` for
    /// a lone `-wal`. Every file in the folder is left byte for byte.
    #[test]
    fn a_strict_read_refuses_a_stray_wal_pair_beside_a_rollback_store_unopened() {
        let (dir, path) = stray_pair_store("strict-stray-pair");
        let strict_reads = |path: &Path| -> Vec<(&'static str, Result<(), StoreError>)> {
            vec![
                ("open_read_only", Store::open_read_only(path).map(drop)),
                (
                    "with_read_only",
                    Store::with_read_only(path, |store| {
                        let n: i64 = store.conn.query_row(
                            "SELECT COUNT(*) FROM events WHERE seq = 1",
                            [],
                            |r| r.get(0),
                        )?;
                        assert_eq!(n, 0, "the stray -wal's row was read over the store");
                        Ok(())
                    })
                    .map(drop),
                ),
                (
                    "open_raw_read_only",
                    Store::open_raw_read_only(path).map(drop),
                ),
                ("stored_label", stored_label(path).map(drop)),
                ("check_on_open", check_on_open(path).map(drop)),
            ]
        };
        let refused = |reads: Vec<(&'static str, Result<(), StoreError>)>, mode: &str| {
            for (read, result) in reads {
                assert!(
                    matches!(result, Err(StoreError::StrayWalPair)),
                    "{mode} {read}: {result:?}"
                );
            }
        };
        let before = folder_bytes(&dir);
        let (reads, created) = without_store_writes(|| strict_reads(&path));
        refused(reads, "scoped");
        assert_eq!(created, Vec::new());
        assert_eq!(folder_bytes(&dir), before, "scoped: nothing changed");
        forbid_store_writes();
        refused(strict_reads(&path), "--read-only");
        assert_eq!(folder_bytes(&dir), before, "--read-only: nothing changed");
        // A lone -wal: SQLite would read it, and make the -shm.
        std::fs::remove_file(side_path(&path, "-shm")).unwrap();
        let before = folder_bytes(&dir);
        refused(strict_reads(&path), "lone -wal");
        assert_eq!(folder_bytes(&dir), before, "lone -wal: no -shm made");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On a filesystem not known to be local, where no lock
    /// holds the header, a writer's preflight refuses a stray pair beside a
    /// rollback-mode store, and a lone `-wal`, before it opens the store or
    /// makes a recovery copy (the injected copy failure would show one), and
    /// so does a guarded read. On a local filesystem a lone `-wal` is
    /// refused as the pair is, at once, not sent to a recovery copy as a
    /// half pair. Every file in the folder is left byte for byte.
    #[test]
    fn a_writer_refuses_stray_wal_sides_on_any_filesystem_without_a_recovery_copy() {
        for (not_local, lone) in [(true, false), (true, true), (false, true)] {
            let case = format!("not_local={not_local} lone={lone}");
            let (dir, path) = stray_pair_store("stray-sides-any-fs");
            if lone {
                std::fs::remove_file(side_path(&path, "-shm")).unwrap();
            }
            let before = folder_bytes(&dir);
            crate::snapshot::NOT_LOCAL.with(|n| n.set(not_local));
            FAIL_AT.with(|f| f.set(Some("recovery_copy")));
            let error = Store::open_with(&path, 100, Upgrade::Refuse).err();
            FAIL_AT.with(|f| f.set(None));
            let read = Store::open_read_only(&path).map(drop);
            crate::snapshot::NOT_LOCAL.with(|n| n.set(false));
            assert!(
                matches!(error, Some(StoreError::StrayWalPair)),
                "{case}: {error:?}"
            );
            assert!(
                matches!(read, Err(StoreError::StrayWalPair)),
                "{case}: {read:?}"
            );
            assert_eq!(
                folder_bytes(&dir),
                before,
                "{case}: nothing changed, no copy"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A lone `-wal` (its frames never checkpointed) or a
    /// lone `-shm` beside a rollback-mode store, on a local filesystem and
    /// off one, is refused with its own kind, never as a half pair, by a
    /// writer's open (before any recovery copy: the injected copy failure
    /// would show one), by the guarded reads, and by the strict ones. Every
    /// file in the folder is left byte for byte.
    #[test]
    fn a_lone_wal_side_beside_a_rollback_store_is_refused_on_every_path() {
        for (lone, other) in [("-wal", "-shm"), ("-shm", "-wal")] {
            for not_local in [false, true] {
                let case = format!("lone {lone}, not_local={not_local}");
                let (dir, path) = stray_pair_store("lone-side-every-path");
                std::fs::remove_file(side_path(&path, other)).unwrap();
                if lone == "-wal" {
                    let frames = std::fs::metadata(side_path(&path, "-wal")).unwrap();
                    assert!(frames.len() > 32, "{case}: the -wal holds frames");
                }
                let before = folder_bytes(&dir);
                let reads = |path: &Path| {
                    [
                        ("open_read_only", Store::open_read_only(path).map(drop)),
                        ("check_on_open", check_on_open(path).map(drop)),
                    ]
                };
                crate::snapshot::NOT_LOCAL.with(|n| n.set(not_local));
                FAIL_AT.with(|f| f.set(Some("recovery_copy")));
                let writer = Store::open_with(&path, 100, Upgrade::Refuse).map(drop);
                FAIL_AT.with(|f| f.set(None));
                let guarded = reads(&path);
                let (strict, created) = without_store_writes(|| reads(&path));
                crate::snapshot::NOT_LOCAL.with(|n| n.set(false));
                assert!(
                    matches!(writer, Err(StoreError::StrayWalPair)),
                    "{case} writer: {writer:?}"
                );
                for (mode, results) in [("guarded", guarded), ("strict", strict)] {
                    for (read, result) in results {
                        assert!(
                            matches!(result, Err(StoreError::StrayWalPair)),
                            "{case} {mode} {read}: {result:?}"
                        );
                    }
                }
                assert_eq!(created, Vec::new(), "{case}");
                assert_eq!(
                    folder_bytes(&dir),
                    before,
                    "{case}: nothing changed, no copy"
                );
                std::fs::remove_dir_all(&dir).unwrap();
            }
        }
    }

    /// A recovery copy never takes a `-wal` beside a store whose header
    /// isn't in WAL mode. With the pair,
    /// a lone `-wal` or a lone `-shm` there it refuses with
    /// [`StoreError::StrayWalPair`] and removes its copy, the folder left
    /// byte for byte. A WAL-mode store's `-wal` is still copied with it.
    #[test]
    fn a_recovery_copy_never_takes_a_wal_beside_a_rollback_store() {
        for gone in [None, Some("-shm"), Some("-wal")] {
            let (dir, path) = stray_pair_store("copy-stray-side");
            if let Some(end) = gone {
                std::fs::remove_file(side_path(&path, end)).unwrap();
            }
            let before = folder_bytes(&dir);
            let copied = copy_for_recovery(&path).map(|copy| copy.0.clone());
            assert!(
                matches!(copied, Err(StoreError::StrayWalPair)),
                "{gone:?}: {copied:?}"
            );
            assert_eq!(folder_bytes(&dir), before, "{gone:?}: no copy left");
            std::fs::remove_dir_all(&dir).unwrap();
        }
        let dir = scratch("copy-wal-store");
        let path = dir.join("coord.sqlite");
        drop(Store::open(&path, 100).unwrap());
        let writer = Connection::open(&path).unwrap();
        writer
            .execute(
                "INSERT INTO events (seq, event) VALUES (?1, ?2)",
                params![1, "live"],
            )
            .unwrap();
        let copy = copy_for_recovery(&path).unwrap();
        assert!(
            side_path(&copy.0, "-wal").exists(),
            "a WAL store's -wal is copied"
        );
        assert!(!side_path(&copy.0, "-shm").exists(), "never a -shm");
        drop(copy);
        drop(writer);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn wal_preflight_and_lease_snapshot_refuse_unconfirmed_locking_even_with_live_sides() {
        use crate::events::{ReadError, Reader};

        let dir = scratch("wal-not-local");
        let path = dir.join("coord.sqlite");
        let held = Store::open(&path, 100).unwrap();
        let check = |live| {
            assert_eq!(side_path(&path, "-wal").exists(), live);
            assert_eq!(side_path(&path, "-shm").exists(), live);
            let before = folder_bytes(&dir);
            crate::snapshot::NOT_LOCAL.with(|n| n.set(true));
            let checked = check_on_open(&path);
            let snapshot = Store::with_read_only_snapshot(&path, |store| store.coordinator());
            let (strict, created) = without_store_writes(|| {
                Store::with_read_only_snapshot(&path, |store| store.coordinator())
            });
            let mail = Store::open_read_only(&path);
            let wait = Reader::open_for_wait(&path, "graph", None);
            let follow = Reader::open(&path, "graph", None);
            crate::snapshot::NOT_LOCAL.with(|n| n.set(false));
            assert!(matches!(checked, Err(StoreError::ReadLockUnconfirmed)));
            assert!(matches!(snapshot, Err(StoreError::ReadLockUnconfirmed)));
            assert!(matches!(strict, Err(StoreError::ReadLockUnconfirmed)));
            assert!(created.is_empty());
            assert!(matches!(mail, Err(StoreError::ReadLockUnconfirmed)));
            for opened in [wait, follow] {
                assert!(matches!(
                    opened,
                    Err(ReadError::Store(StoreError::ReadLockUnconfirmed))
                ));
            }
            assert_eq!(folder_bytes(&dir), before);
            assert!(check_on_open(&path).is_ok());
            assert!(
                Store::with_read_only_snapshot(&path, |store| store.coordinator())
                    .unwrap()
                    .is_some()
            );
        };
        check(true);
        drop(held);
        check(false);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A store already open can warn that its locking is unconfirmed.
    #[test]
    fn a_store_off_a_known_local_filesystem_says_its_locking_is_unconfirmed() {
        let dir = scratch("lock-unconfirmed");
        let path = dir.join("coord.sqlite");
        let store = Store::open(&path, 100).unwrap();
        assert!(!store.lock_unconfirmed(), "a local store");
        crate::snapshot::NOT_LOCAL.with(|n| n.set(true));
        let unconfirmed = store.lock_unconfirmed();
        crate::snapshot::NOT_LOCAL.with(|n| n.set(false));
        assert!(unconfirmed, "a store off a known-local filesystem");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A `-wal` and `-shm` pair left beside a rollback-mode
    /// store (a copy or a partial restore) is no crash recovery. A writer's
    /// open refuses it with its own kind before any recovery copy is made
    /// (the injected copy failure would show one), the store and the pair
    /// are left byte for byte, and the reads refuse with the same kind.
    /// Moving the pair aside, as the hint says, lets the writer open.
    #[test]
    fn a_writer_refuses_a_stray_wal_pair_beside_a_rollback_store_without_a_recovery_copy() {
        let (dir, path) = stray_pair_store("stray-wal-pair");
        let bytes = |path: &Path| {
            ["", "-wal", "-shm"].map(|end| std::fs::read(side_path(path, end)).unwrap())
        };
        let before = bytes(&path);
        assert!(!before[1].is_empty(), "the stray -wal holds frames");
        FAIL_AT.with(|f| f.set(Some("recovery_copy")));
        let error = Store::open_with(&path, 100, Upgrade::Refuse).err();
        FAIL_AT.with(|f| f.set(None));
        assert!(matches!(error, Some(StoreError::StrayWalPair)), "{error:?}");
        assert!(!error.unwrap().to_string().contains("recovery"));
        assert_eq!(recovery_files(&dir), Vec::<String>::new(), "no copy");
        assert!(matches!(
            Store::open_read_only(&path),
            Err(StoreError::StrayWalPair)
        ));
        assert!(matches!(
            check_on_open(&path),
            Err(StoreError::StrayWalPair)
        ));
        assert_eq!(bytes(&path), before, "store and pair untouched");
        for end in ["-wal", "-shm"] {
            std::fs::remove_file(side_path(&path, end)).unwrap();
        }
        drop(Store::open_with(&path, 100, Upgrade::Refuse).unwrap());
        assert!(Store::open_read_only(&path).unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A process killed while it made its recovery copy leaves the copy
    /// behind; a failure there removes it. Either way the store is
    /// untouched, and the next writer's open recovers it, removing a copy
    /// left long enough ago and keeping one another process may be using.
    #[test]
    fn a_failure_while_copying_for_recovery_leaves_the_store_untouched() {
        let dir = scratch("hot-copy-fails");
        let (crashed, committed) = crashed_store(&dir, None);
        let before = crashed_bytes(&crashed);
        FAIL_AT.with(|f| f.set(Some("recovery_copy")));
        let error = Store::open_with(&crashed, 100, Upgrade::Refuse).unwrap_err();
        FAIL_AT.with(|f| f.set(None));
        assert!(error.to_string().contains("recovery_copy"), "{error}");
        assert_eq!(crashed_bytes(&crashed), before, "untouched");
        assert_eq!(recovery_files(&dir), Vec::<String>::new(), "removed");
        // What a killed process leaves: a copy of the store, its journal
        // not yet copied, one an hour old and one just made.
        let old = dir.join("crashed.sqlite.recover-1-1.sqlite");
        let fresh = dir.join("crashed.sqlite.recover-2-2.sqlite");
        for left in [&old, &fresh] {
            std::fs::copy(&crashed, left).unwrap();
        }
        std::fs::copy(side_path(&crashed, "-journal"), side_path(&old, "-journal")).unwrap();
        // Files someone else named with the same prefix are never removed,
        // however old.
        let others = [
            dir.join("crashed.sqlite.recover-manual-backup"),
            dir.join("crashed.sqlite.recover-1-1.sqlite.bak"),
            dir.join("crashed.sqlite.recover-x-1.sqlite"),
        ];
        for other in &others {
            std::fs::write(other, b"keep").unwrap();
        }
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        for file in [old.clone(), side_path(&old, "-journal")]
            .into_iter()
            .chain(others.iter().cloned())
        {
            std::fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(hour_ago)
                .unwrap();
        }
        drop(Store::open_with(&crashed, 100, Upgrade::Refuse).expect("recovers"));
        assert_eq!(
            content(&crashed),
            committed,
            "rolled back to the last commit"
        );
        assert!(!side_path(&crashed, "-journal").exists());
        assert_eq!(
            recovery_files(&dir),
            vec![
                "crashed.sqlite.recover-1-1.sqlite.bak".to_string(),
                "crashed.sqlite.recover-2-2.sqlite".to_string(),
                "crashed.sqlite.recover-manual-backup".to_string(),
                "crashed.sqlite.recover-x-1.sqlite".to_string(),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every store connection commits durably, whatever the upgrade policy.
    #[test]
    fn store_connections_commit_durably() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-durable-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        for upgrade in [Upgrade::Allow, Upgrade::Refuse] {
            let store = Store::open_with(&path, 100, upgrade).unwrap();
            let sync: i64 = store
                .conn
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap();
            let full: i64 = store
                .conn
                .query_row("PRAGMA fullfsync", [], |r| r.get(0))
                .unwrap();
            assert_eq!((sync, full), (2, 1), "{upgrade:?}: FULL and fullfsync");
        }
        let read = open_durable(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let sync: i64 = read
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every refusal after the journal-mode switch puts the store's mode
    /// back, or says it couldn't, and changes nothing.
    #[test]
    fn restore_refusals_put_the_journal_mode_back_or_say_so() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-restore-mode-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open_with(&path, 100, Upgrade::Allow).unwrap());
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let copy = back_up(&reader, &path, "now", "test").unwrap();
        drop(reader);
        let mode_of = |p: &Path| -> String {
            Connection::open(p)
                .unwrap()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap()
        };
        let before = content(&path);
        // A reader takes a shared lock just after the switch: the lock is
        // refused, and the mode goes back (or the refusal says it didn't).
        let mut held = None;
        let refused = restore_checked(&path, &copy, None, || {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("BEGIN; SELECT * FROM meta;").unwrap();
            held = Some(c);
        });
        drop(held);
        match &refused {
            Err(StoreError::Restore(m)) => assert!(
                m.contains("lock") && (mode_of(&path) == "wal" || m.contains("journal mode")),
                "{m}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(content(&path), before, "unchanged");
        // The safety copy can't be written (the store's folder moved away
        // just after the switch): refused, and since the mode can't be put
        // back there either, the refusal says so.
        let moved = dir.with_extension("moved");
        let refused = restore_checked(&path, &copy, None, || {
            std::fs::rename(&dir, &moved).unwrap();
        });
        std::fs::rename(&moved, &dir).unwrap();
        match &refused {
            Err(StoreError::Restore(m)) => assert!(
                m.contains("couldn't be copied first") && m.contains("journal mode"),
                "{m}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(content(&path), before, "unchanged");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every store connection waits the full 30 s for a busy store
    /// (rusqlite's own default is 5 s), whatever it's opened as.
    #[test]
    fn every_store_connection_waits_thirty_seconds() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-busy-wait-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let store = Store::open_with(&path, 100, Upgrade::Allow).unwrap();
        let wait = |c: &Connection| -> i64 {
            c.query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(wait(&store.conn), 30_000);
        drop(store);
        for flags in [OpenFlags::default(), OpenFlags::SQLITE_OPEN_READ_ONLY] {
            assert_eq!(
                wait(&open_durable(&path, flags).unwrap()),
                30_000,
                "{flags:?}"
            );
        }
        let reader = Store::open_read_only(&path).unwrap().unwrap();
        assert_eq!(wait(&reader.conn), 5_000);
        drop(reader);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_held_read_only_snapshot_allows_a_writer_to_commit() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-status-wal-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        let mut writer = Store::open_with(&path, 100, Upgrade::Allow).unwrap();
        let reader = Store::open_read_only(&path).unwrap().unwrap();
        let tx = reader.conn.unchecked_transaction().unwrap();
        let (seq, before) = load(&tx, reader.ttl).unwrap();
        writer.conn.busy_timeout(Duration::ZERO).unwrap();
        writer
            .execute(&Command::Register {
                leaf: Scope::new("new"),
                content: "new".into(),
            })
            .unwrap();
        assert_eq!(
            load(&tx, reader.ttl).unwrap(),
            (seq, before.clone()),
            "one snapshot while the writer commits"
        );
        tx.finish().unwrap();
        assert_ne!(reader.coordinator().unwrap(), before);
        drop(reader);
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A schema 3 store, as a 0.7.0 build left it, at `path`.
    fn schema_3_at(path: &Path) {
        drop(Store::open_with(path, 1_000, Upgrade::Allow).expect("new store"));
        let conn = Connection::open(path).expect("conn");
        conn.execute("UPDATE meta SET value = '3' WHERE key = 'schema'", [])
            .expect("schema 3");
        // Without the tables schema 4 adds, so a test sees a failed
        // upgrade leave none behind.
        conn.execute_batch(&schema_4_tables().iter().fold(String::new(), |mut sql, t| {
            sql.push_str(&format!("DROP TABLE {t};"));
            sql
        }))
        .expect("schema 4 tables dropped");
    }

    /// The tables schema 4 adds to a schema 3 store.
    fn schema_4_tables() -> [&'static str; 5] {
        [
            "msg_links",
            "msg_meta",
            "msg_deferred",
            "entries",
            "entry_events",
        ]
    }

    fn tables_present(path: &Path, names: &[&str]) -> Vec<String> {
        let conn = Connection::open(path).expect("conn");
        names
            .iter()
            .filter(|n| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [n],
                    |r| r.get::<_, i64>(0),
                )
                .expect("count")
                    > 0
            })
            .map(|n| n.to_string())
            .collect()
    }

    fn copies_beside(path: &Path) -> Vec<PathBuf> {
        let dir = path.parent().expect("dir");
        let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.to_string_lossy().contains(".pre-3+msg5-to-10+msg5"))
            .filter(|p| !p.to_string_lossy().ends_with(".synced"))
            .collect();
        out.sort();
        out
    }

    fn schema_at(path: &Path) -> String {
        let conn = Connection::open(path).expect("conn");
        meta(&conn, "schema").expect("meta").unwrap_or_default()
    }

    /// First creation on a file system with no full barrier (an SMB
    /// mount's F_FULLFSYNC): refused with the override named, nothing
    /// published; with the override, created and reported weak, once.
    #[test]
    fn a_first_store_without_a_full_barrier_needs_the_override_and_says_so() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-store-create-barrier-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir(&dir).expect("dir");
        let path = dir.join(".git/mdkg/coord.sqlite");
        NO_BARRIER.with(|f| f.set(true));
        let refused = Store::open_with(&path, 1_000, Upgrade::Refuse);
        NO_BARRIER.with(|f| f.set(false));
        let Err(error) = refused else {
            panic!("no barrier and no override is refused")
        };
        let text = error.to_string();
        assert!(text.contains(PLAIN_FSYNC_ENV), "{text}");
        assert!(text.contains("creation_sync"), "{text}");
        assert!(!path.exists(), "nothing published");
        NO_BARRIER.with(|f| f.set(true));
        PLAIN_FSYNC.with(|f| f.set(true));
        let created = Store::open_with(&path, 1_000, Upgrade::Refuse);
        PLAIN_FSYNC.with(|f| f.set(false));
        NO_BARRIER.with(|f| f.set(false));
        let created = created.expect("created with the override");
        assert!(created.created_weak());
        drop(created);
        let again = Store::open_with(&path, 1_000, Upgrade::Refuse).expect("reopen");
        assert!(!again.created_weak(), "only the creating open reports it");
        drop(again);
        let full = dir.join("full/coord.sqlite");
        let strong = Store::open_with(&full, 1_000, Upgrade::Refuse).expect("full barrier");
        assert!(!strong.created_weak());
        drop(strong);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_new_store_reports_a_failed_sync_of_its_folder_entry() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-store-parent-sync-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir(&dir).expect("dir");
        let path = dir.join(".git/mdkg/coord.sqlite");
        FAIL_AT.with(|f| f.set(Some("store_parent_sync")));
        let failed = Store::open_with(&path, 1_000, Upgrade::Refuse);
        let Err(error) = failed else {
            panic!("an unsynced folder entry is an error")
        };
        assert!(error.to_string().contains("store_parent_sync"), "{error}");
        // The store is published now; a retry syncs the entries again before
        // acknowledging anything, so it fails the same way while the sync
        // does.
        assert!(path.exists(), "published before the failed sync");
        for step in ["store_parent_sync", "store_folder_sync"] {
            FAIL_AT.with(|f| f.set(Some(step)));
            let retry = Store::open_with(&path, 1_000, Upgrade::Refuse);
            let Err(error) = retry else {
                panic!("a retry syncs the entries again ({step})")
            };
            assert!(error.to_string().contains(step), "{error}");
        }
        FAIL_AT.with(|f| f.set(None));
        drop(Store::open_with(&path, 1_000, Upgrade::Refuse).expect("published store opens"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_upgrade_stops_when_its_copy_or_its_folder_cant_be_made_durable() {
        let dir = std::env::temp_dir().join(format!("mdkg-store-copy-sync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("coord.sqlite");
        schema_3_at(&path);
        FAIL_AT.with(|f| f.set(Some("copy_folder_sync")));
        let failed = Store::open_with(&path, 1_000, Upgrade::Allow);
        FAIL_AT.with(|f| f.set(None));
        assert!(failed.is_err());
        assert_eq!(schema_at(&path), "3", "nothing upgraded");
        drop(Store::open_with(&path, 1_000, Upgrade::Allow).expect("retry"));
        assert_eq!(schema_at(&path), SCHEMA_VERSION);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_sync_the_file_system_doesnt_offer_stops_the_upgrade() {
        // The copy's sync and its folder's, each refused as unsupported (no
        // full barrier): without the override, neither settles for a plain
        // fsync, and the upgrade doesn't start.
        for step in ["copy_sync", "copy_folder_barrier", "copy_folder_published"] {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-store-unsupported-{step}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("dir");
            let path = dir.join("coord.sqlite");
            schema_3_at(&path);
            FAIL_AT.with(|f| f.set(Some(step)));
            let failed = Store::open_with(&path, 1_000, Upgrade::Allow);
            FAIL_AT.with(|f| f.set(None));
            assert!(failed.is_err(), "{step}");
            assert_eq!(schema_at(&path), "3", "{step}: nothing upgraded");
            // No copy is left at any step, published or partial.
            assert!(copies_beside(&path).is_empty(), "{step}: no copy left");
            drop(Store::open_with(&path, 1_000, Upgrade::Allow).expect("retry"));
            assert_eq!(schema_at(&path), SCHEMA_VERSION);
            let conn = Connection::open(&path).expect("conn");
            assert_eq!(meta(&conn, "upgrade_barrier").expect("meta"), None);
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn the_plain_fsync_override_upgrades_and_records_the_weaker_guarantee() {
        let dir = std::env::temp_dir().join(format!("mdkg-store-plain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("coord.sqlite");
        schema_3_at(&path);
        FAIL_AT.with(|f| f.set(Some("copy_sync")));
        PLAIN_FSYNC.with(|f| f.set(true));
        let opened = Store::open_with(&path, 1_000, Upgrade::Allow);
        PLAIN_FSYNC.with(|f| f.set(false));
        FAIL_AT.with(|f| f.set(None));
        let opened = opened.expect("upgraded with the override");
        // The open says so, for the CLI's upgrade notice.
        assert!(opened.backup_weak());
        drop(opened);
        assert_eq!(schema_at(&path), SCHEMA_VERSION);
        let conn = Connection::open(&path).expect("conn");
        assert_eq!(
            meta(&conn, "upgrade_barrier").expect("meta").as_deref(),
            Some("fsync")
        );
        drop(conn);
        assert_eq!(copies_beside(&path).len(), 1);
        // So does the copy itself, as `store snapshots` lists it.
        let listed = backups(&path).expect("backups");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].barrier.as_deref(), Some("fsync"));
        // A snapshot under the override is marked; one with the full
        // barrier isn't. Restoring the weak copy says both the copy it
        // read and the one it took first.
        FAIL_AT.with(|f| f.set(Some("copy_sync")));
        PLAIN_FSYNC.with(|f| f.set(true));
        let weak = snapshot(&path, "weak").expect("weak snapshot");
        PLAIN_FSYNC.with(|f| f.set(false));
        FAIL_AT.with(|f| f.set(None));
        let full = snapshot(&path, "full").expect("full snapshot");
        let by_path = |p: &Path| {
            backups(&path)
                .expect("backups")
                .into_iter()
                .find(|b| b.path == p)
                .expect("listed")
                .barrier
        };
        assert_eq!(by_path(&weak).as_deref(), Some("fsync"));
        assert_eq!(by_path(&full), None);
        // The full copy is still marked in itself: only its proof, written
        // once the final folder barrier held, lifts the mark, and a proof
        // of another file doesn't.
        let marked = Connection::open(&full).expect("conn");
        assert_eq!(
            meta(&marked, "backup_barrier").expect("meta").as_deref(),
            Some("fsync")
        );
        drop(marked);
        let proof = std::fs::read_to_string(proof_path(&full)).expect("proof");
        std::fs::write(proof_path(&full), proof.replace("len=", "len=1")).expect("tamper");
        assert_eq!(by_path(&full).as_deref(), Some("fsync"));
        std::fs::write(proof_path(&full), &proof).expect("restore proof");
        assert_eq!(by_path(&full), None);
        let restored = restore(&path, &weak).expect("restore");
        assert_eq!(restored.from_barrier.as_deref(), Some("fsync"));
        assert!(
            !restored.previous_weak,
            "the copy first took the full barrier"
        );
        // The weak copy's marker doesn't stay in the live store, and a
        // full-barrier copy taken after it isn't labelled weak.
        let conn = Connection::open(&path).expect("conn");
        assert_eq!(meta(&conn, "backup_barrier").expect("meta"), None);
        drop(conn);
        let after = snapshot(&path, "after").expect("full snapshot");
        assert_eq!(by_path(&after), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A copy whose folder only a plain fsync could sync, before its publish
    /// or after, is marked.
    #[test]
    fn a_folder_that_settles_for_a_plain_fsync_marks_the_copy() {
        for step in ["copy_folder_barrier", "copy_folder_published"] {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-store-weak-folder-{step}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("dir");
            let path = dir.join("coord.sqlite");
            drop(Store::open_with(&path, 1_000, Upgrade::Allow).expect("store"));
            FAIL_AT.with(|f| f.set(Some(step)));
            PLAIN_FSYNC.with(|f| f.set(true));
            let copy = snapshot(&path, "weak");
            PLAIN_FSYNC.with(|f| f.set(false));
            FAIL_AT.with(|f| f.set(None));
            // Weak before the publish or after it: the copy keeps its own
            // mark, with no proof beside it.
            let copy = copy.expect("snapshot");
            let listed = backups(&path).expect("backups");
            let found = listed.iter().find(|b| b.path == copy).expect("listed");
            assert_eq!(found.barrier.as_deref(), Some("fsync"), "{step}");
            assert!(!proof_path(&copy).exists(), "{step}");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// A restore whose write fails after a weak first copy says that copy is
    /// weak.
    #[test]
    fn a_failed_restore_says_its_first_copy_is_weak() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-store-weak-restore-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("coord.sqlite");
        drop(Store::open_with(&path, 1_000, Upgrade::Allow).expect("store"));
        let copy = snapshot(&path, "full").expect("snapshot");
        NO_BARRIER.with(|f| f.set(true));
        PLAIN_FSYNC.with(|f| f.set(true));
        FAIL_AT.with(|f| f.set(Some("restore_write")));
        let failed = restore(&path, &copy);
        FAIL_AT.with(|f| f.set(None));
        PLAIN_FSYNC.with(|f| f.set(false));
        NO_BARRIER.with(|f| f.set(false));
        match failed {
            Err(StoreError::Restore(m)) => {
                assert!(m.contains("the copy failed"), "{m}");
                assert!(m.contains("plain fsync only"), "{m}");
            }
            other => panic!("{other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_ambiguous_commit_keeps_the_copy_and_a_clean_failure_removes_it() {
        let dir = std::env::temp_dir().join(format!("mdkg-store-ambiguous-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("coord.sqlite");
        schema_3_at(&path);
        // Before the commit: the store is as it was, so the copy goes.
        FAIL_AT.with(|f| f.set(Some("before_commit")));
        assert!(Store::open_with(&path, 1_000, Upgrade::Allow).is_err());
        FAIL_AT.with(|f| f.set(None));
        assert_eq!(schema_at(&path), "3");
        assert!(copies_beside(&path).is_empty());
        // Its proof went with it, and the retry's copy, under the same
        // name, reads fully synced.
        let names = |p: &Path| -> Vec<String> {
            std::fs::read_dir(p.parent().expect("dir"))
                .expect("dir")
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".synced"))
                .collect()
        };
        assert!(names(&path).is_empty(), "no orphan proof");
        let retried = Store::open_with(&path, 1_000, Upgrade::Allow).expect("retry");
        assert!(!retried.backup_weak());
        drop(retried);
        let listed = backups(&path).expect("backups");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].barrier, None, "fully synced");
        // A proof of another generation never vouches for a copy.
        let copy = listed[0].path.clone();
        let proof = std::fs::read_to_string(proof_path(&copy)).expect("proof");
        let generation = proof
            .split(' ')
            .find_map(|w| w.strip_prefix("gen="))
            .expect("gen")
            .to_string();
        std::fs::write(
            proof_path(&copy),
            proof.replace(&generation, "0123456789abcdef"),
        )
        .expect("other generation");
        assert_eq!(
            backups(&path).expect("backups")[0].barrier.as_deref(),
            Some("fsync")
        );
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("dir");
        schema_3_at(&path);
        // After the commit frame: the store may read back upgraded, so the
        // copy stays.
        FAIL_AT.with(|f| f.set(Some("after_commit")));
        assert!(Store::open_with(&path, 1_000, Upgrade::Allow).is_err());
        FAIL_AT.with(|f| f.set(None));
        assert_eq!(schema_at(&path), SCHEMA_VERSION);
        assert_eq!(copies_beside(&path).len(), 1, "the recovery copy stays");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn backup_proofs_survive_device_changes_without_trusting_other_copy_metadata() {
        use std::os::unix::fs::MetadataExt;

        let dir = std::env::temp_dir().join(format!(
            "mdkg-store-proof-reboot-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("coord.sqlite");
        drop(Store::open(&path, 1_000).expect("store"));
        let copy = snapshot(&path, "reboot").expect("snapshot");
        let conn = Connection::open(&copy).expect("copy");
        let generation = meta(&conn, "backup_generation").unwrap().unwrap();
        drop(conn);
        let file = std::fs::metadata(&copy).unwrap();
        let legacy = format!(
            "mdkg-copy-synced gen={generation} dev={} ino={} len={} mtime={}.{}\n",
            file.dev() ^ 1,
            file.ino(),
            file.len(),
            file.mtime(),
            file.mtime_nsec()
        );
        std::fs::write(proof_path(&copy), &legacy).unwrap();
        let barrier = || {
            backups(&path)
                .unwrap()
                .into_iter()
                .find(|b| b.path == copy)
                .unwrap()
                .barrier
        };
        assert_eq!(
            barrier(),
            None,
            "reboot must not weaken a fully synced copy"
        );
        assert_eq!(
            std::fs::read_to_string(proof_path(&copy)).unwrap(),
            legacy,
            "read-only listing must not rewrite legacy proofs"
        );
        let stable = proof_of(&copy, &generation).unwrap();
        assert!(
            !stable.contains(" dev="),
            "new proofs must not persist device numbers"
        );
        for proof in [&legacy, &stable] {
            for altered in [
                proof.replace(&generation, "other-generation"),
                proof.replace(
                    &format!("ino={}", file.ino()),
                    &format!("ino={}", file.ino() ^ 1),
                ),
                proof.replace(
                    &format!("len={}", file.len()),
                    &format!("len={}", file.len() + 1),
                ),
                proof.replace("mtime=", "mtime=1"),
            ] {
                std::fs::write(proof_path(&copy), altered).unwrap();
                assert_eq!(barrier().as_deref(), Some("fsync"));
            }
            std::fs::write(proof_path(&copy), proof).unwrap();
            assert_eq!(barrier(), None);
        }
        std::fs::write(proof_path(&copy), legacy).unwrap();
        assert_eq!(
            restore(&path, &copy).unwrap().from_barrier,
            None,
            "restore must recognize the old proof after a device change"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_commit_keeps_the_copy_even_when_the_store_reads_back_unchanged() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-store-commit-failed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("coord.sqlite");
        schema_3_at(&path);
        FAIL_AT.with(|f| f.set(Some("commit_failed")));
        assert!(Store::open_with(&path, 1_000, Upgrade::Allow).is_err());
        FAIL_AT.with(|f| f.set(None));
        assert_eq!(schema_at(&path), "3", "the readback shows schema 3");
        assert_eq!(copies_beside(&path).len(), 1, "yet the copy stays");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_commit_sqlite_itself_refuses_rolls_back_and_keeps_the_copy() {
        let dir = std::env::temp_dir().join(format!("mdkg-store-fk-commit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("coord.sqlite");
        schema_3_at(&path);
        // A deferred foreign key fails at COMMIT: SQLite's own error, not
        // an injected one before the call.
        FAIL_AT.with(|f| f.set(Some("deferred_fk")));
        let e = Store::open_with(&path, 1_000, Upgrade::Allow).expect_err("COMMIT fails");
        FAIL_AT.with(|f| f.set(None));
        assert!(e.to_string().contains("FOREIGN KEY"), "{e}");
        // Rolled back whole: schema 3, and nothing the transaction wrote.
        assert_eq!(schema_at(&path), "3");
        let conn = Connection::open(&path).expect("open");
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('fk_parent', 'fk_child')",
                [],
                |r| r.get(0),
            )
            .expect("tables");
        assert_eq!(tables, 0);
        drop(conn);
        // Nor any table schema 4 adds (the fixture has none of them).
        assert_eq!(
            tables_present(&path, &schema_4_tables()),
            Vec::<String>::new()
        );
        // An error from COMMIT counts as unknown: the copy stays.
        assert_eq!(copies_beside(&path).len(), 1, "the copy stays");
        // And the next open upgrades as usual.
        Store::open_with(&path, 1_000, Upgrade::Allow).expect("upgrades");
        assert_eq!(schema_at(&path), SCHEMA_VERSION);
        assert_eq!(tables_present(&path, &schema_4_tables()).len(), 5);
        std::fs::remove_dir_all(&dir).ok();
    }
}
