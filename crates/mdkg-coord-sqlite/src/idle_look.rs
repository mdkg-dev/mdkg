//! One look at a coordinator store that may be an idle WAL (no -wal and
//! no -shm beside it), for a strict read-only watch.
//!
//! A look holds this process's gate of the store's inode exclusively
//! ([`crate::snapshot`]) and SQLite's SHARED lock on the main file,
//! taken through an immutable connection's own handle
//! ([`HeaderConnection::lock_shared`]). Under that lock no SQLite
//! connection, in this process or another, can take the EXCLUSIVE lock its
//! WAL close deletes the -wal under. So a -wal that exists, or comes to
//! exist, while the look holds the lock still exists when the look checks
//! again, and the look is discarded. With no side file before and after,
//! nothing SQLite does changed the main file in between, and the immutable
//! read of it was a whole-read stable snapshot.
//!
//! - **Idle branch** (no `-wal`, `-shm` or `-journal`, the header in WAL
//!   mode): `read` runs on the immutable connection. The look is admitted
//!   only if the main file's lstat ([`state`]) and the side files
//!   are unchanged after it and SQLite's handle says the name wasn't moved.
//! - **Strict branch** (any side file, or a header not in WAL mode): the
//!   unchanged strict open ([`Store::open_read_only`]), under the same lock
//!   until `read` is done, so the last writer can't delete the side files
//!   between its check and its open (the last-writer race).
//!
//! A look creates no file, writes no byte of the store or its side files,
//! and takes no read mark when the whole process forbids store writes (the
//! CLI's `--read-only`): the only interface this idle-WAL watch serves.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, ffi};

use crate::sqlite_header::HeaderConnection;
use crate::store::{Store, StoreError, side_path, store_file_present};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod trace;

/// Which read a look ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Branch {
    /// The immutable read of the main file, with no side file beside it.
    Idle,
    /// The strict open, a side file being there.
    Strict,
}

/// What one look found.
#[derive(Debug, PartialEq, Eq)]
pub enum Looked<T> {
    /// The read ran, and the look stands.
    Admitted(T, Branch),
    /// The store changed under the idle read (a writer came, the file moved
    /// or was rewritten): the read is dropped. Look again at once.
    /// `sides`: a side file is there now, so the next look is strict.
    Discarded { sides: bool },
    /// A capture, probe, or a PENDING or EXCLUSIVE lock (a writer closing,
    /// a restore) holds the store: wait for the next wake.
    Busy,
    /// Only one WAL side file is there (a writer mid-open, or a killed
    /// writer's empty -wal): reading it would create the other. Wait.
    HalfPair(&'static str),
}

/// A look's failure: `idle` when the immutable read failed with the store
/// unchanged around it (an error a stable look gives, surfaced only when
/// the next look gives it too), else the strict open's own refusal.
#[derive(Debug)]
pub struct Failed<E> {
    pub error: E,
    pub idle: bool,
}

impl<E> Failed<E> {
    fn strict(error: impl Into<E>) -> Self {
        Self {
            error: error.into(),
            idle: false,
        }
    }
}

/// Why K8's idle-WAL watch couldn't be enabled for a store path.
#[derive(Debug)]
pub enum SupportError {
    /// This host, process mode, or filesystem cannot hold K8's no-write
    /// guarantee (`api.idle_wal_unsupported`).
    Unsupported(String),
    /// Probing the store path itself failed with a store/path error that must
    /// surface as-is rather than as `api.idle_wal_unsupported` (K8 F3).
    Store(StoreError),
}

/// Whether K8's idle-WAL watch can hold its guarantee for the store at
/// `path` here: a Unix host whose process forbids every store write, with
/// the store (or its nearest existing ancestor when absent) on a known-local
/// filesystem. Preserves non-ENOENT path errors so absent stores and dangling
/// links surface their own guidance (K8 F3).
pub fn check_supported(path: &Path) -> Result<(), SupportError> {
    if !cfg!(unix) {
        return Err(SupportError::Unsupported(
            "it needs a Unix host's SQLite locking".to_owned(),
        ));
    }
    if !crate::store::process_forbids_store_writes() {
        return Err(SupportError::Unsupported(
            "only a process that forbids every store write (the CLI's --read-only) reads \
             an idle WAL without a -shm read mark; scoped read-only queries on an idle \
             WAL store aren't supported yet"
                .to_owned(),
        ));
    }
    match crate::snapshot::known_local_fs(path) {
        Ok(true) => Ok(()),
        Ok(false) => Err(SupportError::Unsupported(
            "the store isn't on a known-local filesystem with SQLite's POSIX locking".to_owned(),
        )),
        Err(error) => Err(SupportError::Store(StoreError::Io(error))),
    }
}

/// The path K8 looks at: the store's, with links resolved, since SQLite
/// names the side files after the file it opens. Checks the routing fence and
/// `store_file_present` first so routed stores, absent stores, and dangling
/// links preserve their existing refusals and repair guidance (K8 F3).
pub fn resolve(path: &Path) -> Result<PathBuf, StoreError> {
    crate::managed::fence(path)?;
    if !store_file_present(path)? {
        return Err(StoreError::ReadAbsent);
    }
    std::fs::canonicalize(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            StoreError::ReadAbsent
        } else {
            StoreError::Io(e)
        }
    })
}

/// One look at the store at `path` (resolved, [`resolve`]), running `read`
/// on whichever branch the store's state picks. Enforces the process-wide
/// write-forbid precondition itself so no caller can run the strict branch
/// without `readonly_shm=1`.
pub fn look<T, E: From<StoreError>>(
    path: &Path,
    read: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<Looked<T>, Failed<E>> {
    if !crate::store::process_forbids_store_writes() {
        return Err(Failed::strict(StoreError::Log(
            "strict read-only idle look requires process-wide forbid_store_writes".into(),
        )));
    }
    crate::managed::fence(path).map_err(Failed::strict)?;
    match crate::snapshot::with_source_gate_held(path, |gated| held(path, gated, read)) {
        Ok(looked) => looked,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(Looked::Busy),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match store_file_present(path) {
            Ok(false) => Err(Failed::strict(StoreError::ReadAbsent)),
            Ok(true) => Ok(Looked::Discarded {
                sides: sides_present(path),
            }),
            Err(link) => Err(Failed::strict(StoreError::Io(link))),
        },
        Err(e) => Err(Failed::strict(StoreError::Io(e))),
    }
}

/// The main file's lstat (device, inode, length, mtime and ctime to the
/// nanosecond) and each side file's (device, inode): never a descriptor of
/// its own (K8 N5), whose close would drop this process's POSIX locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct State {
    main: [i64; 7],
    sides: [Option<(u64, u64)>; 3],
}

impl State {
    fn identity(&self) -> (u64, u64) {
        (self.main[0] as u64, self.main[1] as u64)
    }

    fn sides(&self) -> bool {
        self.sides.iter().any(Option::is_some)
    }
}

const SIDES: [&str; 3] = ["-wal", "-shm", "-journal"];

fn sides_present(path: &Path) -> bool {
    SIDES
        .iter()
        .any(|end| std::fs::symlink_metadata(side_path(path, end)).is_ok())
}

pub(crate) fn state(path: &Path) -> std::io::Result<State> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path)?;
    let main = [
        m.dev() as i64,
        m.ino() as i64,
        m.len() as i64,
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    ];
    let mut sides = [None; 3];
    for (slot, end) in sides.iter_mut().zip(SIDES) {
        *slot = match std::fs::symlink_metadata(side_path(path, end)) {
            Ok(side) => Some((side.dev(), side.ino())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
    }
    Ok(State { main, sides })
}

/// The look, with the gate held on `gated`.
fn held<T, E: From<StoreError>>(
    path: &Path,
    gated: (u64, u64),
    read: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<Looked<T>, Failed<E>> {
    #[cfg(test)]
    trace::at(trace::Point::BeforeOpen);
    if !store_file_present(path).map_err(|e| Failed::strict(StoreError::Io(e)))? {
        return Err(Failed::strict(StoreError::ReadAbsent));
    }
    let header =
        HeaderConnection::open_immutable(path).map_err(|e| Failed::strict(StoreError::from(e)))?;
    match header.lock_shared() {
        Ok(()) => {}
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::DatabaseBusy =>
        {
            return Ok(Looked::Busy);
        }
        Err(e) => return Err(Failed::strict(StoreError::from(e))),
    }
    #[cfg(test)]
    trace::at(trace::Point::Locked);
    let looked = locked(path, gated, &header, read);
    // Unlocked and closed whatever the look found; the close would release
    // the lock anyway.
    let _ = header.unlock();
    let _ = header.close();
    looked
}

/// The look, with the gate on `gated` and SQLite's SHARED lock on `header` held.
fn locked<T, E: From<StoreError>>(
    path: &Path,
    gated: (u64, u64),
    header: &HeaderConnection,
    read: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<Looked<T>, Failed<E>> {
    let io = |e: std::io::Error| Failed::strict(StoreError::Io(e));
    let sqlite = |e: rusqlite::Error| Failed::strict(StoreError::from(e));
    if header.has_moved().map_err(sqlite)? {
        return Ok(Looked::Discarded {
            sides: sides_present(path),
        });
    }
    let before = match state(path) {
        Ok(before) => before,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Looked::Discarded { sides: false });
        }
        Err(e) => return Err(io(e)),
    };
    // Bind the in-process gate, the locked SQLite handle, and the path to the
    // same inode before picking a branch.
    if before.identity() != gated || header.has_moved().map_err(sqlite)? {
        return Ok(Looked::Discarded {
            sides: before.sides(),
        });
    }
    let versions = header.read_format_versions().map_err(sqlite)?;
    if before.sides() || versions != [2, 2] {
        let journal = before.sides[2].is_some();
        return strict(path, gated, header, journal, read);
    }
    let read = match crate::store::strict_read::validate_read_only_connection(header.connection()) {
        Ok(Some(_)) => read(header.connection()),
        Ok(None) => Err(StoreError::ReadAbsent.into()),
        Err(error) => Err(error.into()),
    };
    #[cfg(test)]
    trace::at(trace::Point::Read);
    if header.has_moved().map_err(sqlite)? {
        return Ok(Looked::Discarded {
            sides: sides_present(path),
        });
    }
    let after = match state(path) {
        Ok(after) => after,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Looked::Discarded { sides: false });
        }
        Err(e) => return Err(io(e)),
    };
    let moved = header.has_moved().map_err(sqlite)?;
    let stable = !moved && after == before;
    match read {
        Ok(found) if stable => Ok(Looked::Admitted(found, Branch::Idle)),
        Err(error) if stable => Err(Failed { error, idle: true }),
        _ => Ok(Looked::Discarded {
            sides: after.sides(),
        }),
    }
}

enum StrictOutcome<T, E> {
    Admitted(T),
    Absent,
    ReadErr(E),
    OpenErr(StoreError),
}

/// The strict branch: the strict open, bound to the look's SHARED lock and
/// checked for replacement before and after reading.
fn strict<T, E: From<StoreError>>(
    path: &Path,
    gated: (u64, u64),
    header: &HeaderConnection,
    journal: bool,
    read: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<Looked<T>, Failed<E>> {
    let io = |e: std::io::Error| Failed::strict(StoreError::Io(e));
    let sqlite = |e: rusqlite::Error| Failed::strict(StoreError::from(e));
    let outcome = match Store::open_read_only_connection_locked(path, header) {
        Ok(Some(conn)) => match read(&conn) {
            Ok(found) => StrictOutcome::Admitted(found),
            Err(error) => StrictOutcome::ReadErr(error),
        },
        Ok(None) => StrictOutcome::Absent,
        Err(error) => StrictOutcome::OpenErr(error),
    };
    #[cfg(test)]
    trace::at(trace::Point::StrictRead);
    if header.has_moved().map_err(sqlite)? {
        return Ok(Looked::Discarded {
            sides: sides_present(path),
        });
    }
    let after = match state(path) {
        Ok(after) => after,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Looked::Discarded { sides: false });
        }
        Err(e) => return Err(io(e)),
    };
    if after.identity() != gated || header.has_moved().map_err(sqlite)? {
        return Ok(Looked::Discarded {
            sides: after.sides(),
        });
    }
    match outcome {
        StrictOutcome::Admitted(found) => Ok(Looked::Admitted(found, Branch::Strict)),
        StrictOutcome::Absent => Err(Failed::strict(StoreError::ReadAbsent)),
        StrictOutcome::ReadErr(error) => Err(Failed { error, idle: false }),
        // A rollback journal beside a WAL store with neither WAL side: the
        // immutable read would ignore it, and only a writer recovers it.
        StrictOutcome::OpenErr(StoreError::ReadIdleWal) if journal => Err(Failed::strict(
            StoreError::ReadRecoveryRequired(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_CANTOPEN),
                Some("a -journal is beside the idle WAL store".to_owned()),
            )),
        )),
        StrictOutcome::OpenErr(StoreError::ReadIdleWal) => Ok(Looked::Discarded { sides: false }),
        StrictOutcome::OpenErr(StoreError::ReadWouldCreate(missing)) => {
            Ok(Looked::HalfPair(missing))
        }
        StrictOutcome::OpenErr(e) => Err(Failed::strict(e)),
    }
}

/// Fast non-sleeping yield attempts before handing off to the bounded backoff
/// retry ([`crate::store::READ_BUSY_WAIT`]) when a cross-process writer holds
/// SQLite's EXCLUSIVE lock (typically during WAL close/checkpoint).
const FAST_BUSY_YIELDS: usize = 16;

/// Outcome of [`probe_idle_wal_or_live`] / [`probe_idle_wal_or_live_owned`].
pub(crate) enum ProbeOutcome<T> {
    /// Read completed safely under the SHARED lock (immutable or active WAL).
    Handled(T),
    /// Confirmed absent or uninitialized (< 20 bytes) — caller MUST return
    /// absent/empty immediately without reopening SQLite.
    Absent,
    /// Confirmed non-WAL rollback mode (or non-Unix) — caller may safely open
    /// read-only SQLite without creating `-wal`/`-shm`.
    NormalOpen,
}

/// Race-safe read of a store without creating `-wal` or `-shm` side files:
///
/// - On a cold, idle WAL store (`[2, 2]` header, all sidecars absent) on a
///   known-local Unix filesystem: reads via `HeaderConnection::open_immutable`
///   under both the blocking in-process source gate and SQLite's SHARED lock,
///   verifies that `orig_path` resolves to the gated inode before and after
///   the read, and verifies `lstat` stability and `!has_moved()`.
/// - On an active live WAL store (both `-wal` and `-shm` already present):
///   invokes `live(&canonical, &header, gated)` **while holding** both the
///   source gate and SQLite's SHARED lock, preventing a closing writer from
///   unlinking sidecars in the handoff gap.
/// - On a half-pair (`-wal` without `-shm` or vice versa): retries, as on
///   contention, while a writer finishes making or removing its side files,
///   and refuses with [`StoreError::ReadWouldCreate`] once one has stayed
///   for `HALF_PAIR_WAIT`, so no sidecar is created.
/// - On cross-process SQLite `DatabaseBusy` contention: backs off up to
///   [`crate::store::READ_BUSY_WAIT`] independently of mailbox polling config,
///   then returns [`StoreError::Sqlite`] (`SQLITE_BUSY`) rather than falling
///   back to sidecar-creating SQLite opens.
/// - Under [`with_read_deadline`], stops waiting at the caller's deadline,
///   including for the in-process gate, and returns `SQLITE_BUSY` (also for
///   a half pair not yet seen for `HALF_PAIR_WAIT`).
/// - Returns [`ProbeOutcome::Absent`] when the store is confirmed absent or
///   uninitialized (< 20 bytes) so callers never reopen SQLite on a racing
///   WAL file, and [`ProbeOutcome::NormalOpen`] only when a normal read-only
///   open is confirmed safe without creating `-wal`/`-shm`.
/// - `immutable` / `live` closures may run more than once on contention
///   (e.g. cold-WAL wakeup or busy retry), so callers must be idempotent and
///   reset any captured per-attempt state at the start of the closure.
pub(crate) fn probe_idle_wal_or_live<T>(
    orig_path: &Path,
    mut immutable: impl FnMut(&Connection, (u64, u64)) -> Result<T, StoreError>,
    live: impl FnMut(&Path, &HeaderConnection, (u64, u64)) -> Result<T, StoreError>,
) -> Result<ProbeOutcome<T>, StoreError> {
    probe_idle_wal_or_live_owned(
        orig_path,
        |conn, gated| {
            let res = immutable(&conn, gated);
            (conn, res)
        },
        live,
    )
}

enum ProbeStep<T> {
    Done(ProbeOutcome<T>),
    Contended,
    /// One WAL side file without the other, seen under the SHARED lock: a
    /// writer between making its side files or removing them.
    HalfPair(&'static str),
}

/// How long a probe waits for a writer to finish making or removing its
/// WAL side files before a half pair is refused as
/// [`StoreError::ReadWouldCreate`]. A writer's own window is short; this
/// only bounds the wait on a half pair a stopped writer left.
const HALF_PAIR_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

thread_local! {
    /// The deadline of the waits of this thread's store reads
    /// ([`with_read_deadline`]).
    static READ_DEADLINE: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

/// Runs `f` with its store reads' waits for a held lock, a writer's half
/// pair or the in-process gate ending by `deadline`: a read that meets one
/// past it looks once and fails with `SQLITE_BUSY`
/// ([`StoreError::is_contended`]). A nested scope keeps the earlier of the
/// two; `None` adds no deadline.
pub fn with_read_deadline<T>(deadline: Option<std::time::Instant>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::time::Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            READ_DEADLINE.with(|d| d.set(self.0));
        }
    }
    let prev = READ_DEADLINE.with(std::cell::Cell::get);
    let next = match (prev, deadline) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let _restore = Restore(READ_DEADLINE.with(|d| d.replace(next)));
    f()
}

/// Caps a read's SQLite busy timeout at the time left in its read scope.
pub(crate) fn clamp_read_wait(cap: std::time::Duration) -> std::time::Duration {
    READ_DEADLINE.with(|deadline| {
        deadline.get().map_or(cap, |at| {
            cap.min(at.saturating_duration_since(std::time::Instant::now()))
        })
    })
}

/// Owned-connection variant of [`probe_idle_wal_or_live`] so callers like
/// [`crate::Store::with_read_only`] can temporarily wrap the locked immutable
/// [`Connection`] in a [`crate::Store`] and hand it back for stability checks
/// and unlock without opening a second file descriptor. Closures may run more
/// than once on contention (cold-WAL wakeup or busy retry).
pub(crate) fn probe_idle_wal_or_live_owned<T>(
    orig_path: &Path,
    mut immutable: impl FnMut(Connection, (u64, u64)) -> (Connection, Result<T, StoreError>),
    mut live: impl FnMut(&Path, &HeaderConnection, (u64, u64)) -> Result<T, StoreError>,
) -> Result<ProbeOutcome<T>, StoreError> {
    if !cfg!(unix) || orig_path.as_os_str().is_empty() {
        return Ok(ProbeOutcome::NormalOpen);
    }
    crate::managed::fence(orig_path)?;
    if !store_file_present(orig_path)? {
        return Ok(ProbeOutcome::Absent);
    }
    let caller = READ_DEADLINE.with(std::cell::Cell::get);
    let mut try_once = || -> Result<ProbeStep<T>, StoreError> {
        let canonical = match std::fs::canonicalize(orig_path) {
            Ok(canonical) => canonical,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ProbeStep::Done(ProbeOutcome::Absent));
            }
            Err(e) => return Err(StoreError::Io(e)),
        };
        if !crate::snapshot::known_local_fs(&canonical)? {
            // On a filesystem without confirmed POSIX locking, never fall
            // through to an unlocked WAL SQLite open regardless of transient
            // sidecar presence. Return a terminal `Absent` on NotFound /
            // UnexpectedEof so a cold WAL store appearing before reopen cannot
            // be opened unlocked, and propagate all other read errors.
            let mut hdr = [0u8; 20];
            match crate::snapshot::read_header(&canonical, &mut hdr) {
                Ok(()) => {
                    if hdr[18] == 2 && hdr[19] == 2 {
                        return Err(StoreError::ReadIdleWal);
                    }
                    return Ok(ProbeStep::Done(ProbeOutcome::NormalOpen));
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    return Ok(ProbeStep::Done(ProbeOutcome::Absent));
                }
                Err(e) => return Err(StoreError::Io(e)),
            }
        }
        let step = crate::snapshot::with_source_gate_blocking(&canonical, caller, |gated| {
            if !store_file_present(&canonical)? {
                return Ok(ProbeStep::Done(ProbeOutcome::Absent));
            }
            let header = HeaderConnection::open_immutable(&canonical)?;
            match header.lock_shared() {
                Ok(()) => {}
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::DatabaseBusy =>
                {
                    let _ = header.close();
                    // In WAL mode SQLite's main-file EXCLUSIVE lock is taken by
                    // the last closing connection while checkpointing and
                    // unlinking sidecars. Never fall back to an unlocked open
                    // in that window: retry under the SHARED lock until the
                    // writer finishes, then read immutably or fail with
                    // `SQLITE_BUSY`.
                    return Ok(ProbeStep::Contended);
                }
                Err(e) => {
                    let _ = header.close();
                    return Err(StoreError::from(e));
                }
            }
            let (header, probed) = probe_locked_or_live(
                orig_path,
                &canonical,
                gated,
                header,
                &mut immutable,
                &mut live,
            );
            let _ = header.unlock();
            let _ = header.close();
            probed
        });
        match step {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e)) => Err(e),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(StoreError::ReadIdleWal),
            Err(e) if crate::snapshot::gate_timed_out(&e) => Ok(ProbeStep::Contended),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(ProbeStep::Done(ProbeOutcome::Absent))
            }
            Err(e) => Err(StoreError::Io(e)),
        }
    };
    // Cross-process writer still holds SQLite's EXCLUSIVE lock (e.g., slow
    // checkpoint + fsync), or is between making or removing its side files:
    // after a few yields, back off using the crate's approved uncounted
    // `wake::Waiter::polling` primitive with SQLite-local bounds (5 ms..250 ms,
    // independent of mailbox polling config). Contention ends the wait at
    // `READ_BUSY_WAIT` from the start; a half pair at `HALF_PAIR_WAIT` from
    // when it was first seen, never past both; the caller's deadline ends
    // either with busy, after one look.
    let started = std::time::Instant::now();
    let busy = || {
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".into()),
        ))
    };
    let mut half_since = None;
    let mut ended = |step: ProbeStep<T>| -> Option<Result<ProbeOutcome<T>, StoreError>> {
        let now = std::time::Instant::now();
        let waited = now.duration_since(started);
        match step {
            ProbeStep::Done(value) => return Some(Ok(value)),
            ProbeStep::HalfPair(missing) => {
                #[cfg(test)]
                trace::at(trace::Point::HalfPair);
                // Still a half pair: no writer is finishing it, so reading
                // it would create the missing side.
                if now.duration_since(*half_since.get_or_insert(now)) >= HALF_PAIR_WAIT {
                    return Some(Err(StoreError::ReadWouldCreate(missing)));
                }
            }
            ProbeStep::Contended => {
                #[cfg(test)]
                trace::at(trace::Point::Contended);
                half_since = None;
                if waited >= crate::store::READ_BUSY_WAIT {
                    return Some(Err(busy()));
                }
            }
        }
        let latest = crate::store::READ_BUSY_WAIT + HALF_PAIR_WAIT;
        (waited >= latest || caller.is_some_and(|at| now >= at)).then(|| Err(busy()))
    };
    for _ in 0..FAST_BUSY_YIELDS {
        if let Some(result) = ended(try_once()?) {
            return result;
        }
        std::thread::yield_now();
    }
    match crate::wake::Waiter::polling("sql_lock_busy")
        .uncounted()
        .with_poll_bounds(
            std::time::Duration::from_millis(5),
            std::time::Duration::from_millis(250),
        )
        .wait_for_rung(caller, None, &mut |_| {}, || try_once().map(&mut ended))?
    {
        crate::wake::Waited::Found(result) => result,
        crate::wake::Waited::Deadline
        | crate::wake::Waited::Stale
        | crate::wake::Waited::Stopped => Err(busy()),
    }
}

fn probe_locked_or_live<T>(
    orig_path: &Path,
    canonical: &Path,
    gated: (u64, u64),
    header: HeaderConnection,
    immutable: &mut impl FnMut(Connection, (u64, u64)) -> (Connection, Result<T, StoreError>),
    live: &mut impl FnMut(&Path, &HeaderConnection, (u64, u64)) -> Result<T, StoreError>,
) -> (HeaderConnection, Result<ProbeStep<T>, StoreError>) {
    match header.has_moved() {
        Ok(true) => return (header, Err(crate::activity::replaced())),
        Ok(false) => {}
        Err(e) => return (header, Err(StoreError::from(e))),
    }
    let before = match state(canonical) {
        Ok(before) => before,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (header, Ok(ProbeStep::Done(ProbeOutcome::Absent)));
        }
        Err(e) => return (header, Err(StoreError::Io(e))),
    };
    match header.has_moved() {
        Ok(moved) if before.identity() != gated || moved => {
            return (header, Err(crate::activity::replaced()));
        }
        Ok(_) => {}
        Err(e) => return (header, Err(StoreError::from(e))),
    }
    // Bind the caller's original path (which may be a symlink) to the locked
    // canonical inode before reading so a retargeted symlink can never pair
    // one file's schema with another file's identity.
    match crate::activity::identity_at(orig_path) {
        Ok(id) if id != Some(gated) => return (header, Err(crate::activity::replaced())),
        Ok(_) => {}
        Err(e) => return (header, Err(e)),
    }
    let format = match header.read_format_versions() {
        Ok(format) => format,
        Err(e) => return (header, Err(StoreError::from(e))),
    };
    let [wal_side, shm_side, journal_side] = before.sides;
    if journal_side.is_some() {
        // A stray rollback journal beside a WAL-mode store (`[2, 2]`) must not
        // fall through to an unlocked SQLite open (which could create
        // `-wal`/`-shm` on a cold WAL store). Return a typed recovery refusal;
        // only genuine non-WAL rollback stores fall through.
        if format == [2, 2] {
            return (
                header,
                Err(StoreError::ReadRecoveryRequired(
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
                        Some("stray rollback journal beside WAL store".into()),
                    ),
                )),
            );
        }
        return (header, Ok(ProbeStep::Done(ProbeOutcome::NormalOpen)));
    }
    if wal_side.is_some() != shm_side.is_some() {
        let missing = if wal_side.is_none() { "-wal" } else { "-shm" };
        return (header, Ok(ProbeStep::HalfPair(missing)));
    }
    if wal_side.is_some() && shm_side.is_some() {
        // Active WAL pair already on disk: hold the SHARED lock across the
        // live-WAL open so a closing writer cannot unlink sidecars in between.
        let value = match live(canonical, &header, gated) {
            Ok(v) => v,
            Err(e) => return (header, Err(e)),
        };
        let moved = match header.has_moved() {
            Ok(m) => m,
            Err(e) => return (header, Err(StoreError::from(e))),
        };
        match crate::activity::identity_at(orig_path) {
            Ok(id) if id != Some(gated) || moved => {
                return (header, Err(crate::activity::replaced()));
            }
            Ok(_) => return (header, Ok(ProbeStep::Done(ProbeOutcome::Handled(value)))),
            Err(e) => return (header, Err(e)),
        }
    }
    // All sidecars absent.
    if format != [2, 2] {
        // Non-WAL (rollback journal mode) with no hot journal: read-only
        // SQLite open creates no -wal or -shm sidecars.
        return (header, Ok(ProbeStep::Done(ProbeOutcome::NormalOpen)));
    }
    let (conn, value) = immutable(header.into_connection(), gated);
    let header = HeaderConnection::from_connection(conn);
    match header.has_moved() {
        Ok(true) => return (header, Err(crate::activity::replaced())),
        Ok(false) => {}
        Err(e) => return (header, Err(StoreError::from(e))),
    }
    let after = match state(canonical) {
        Ok(after) => after,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (header, Err(crate::activity::replaced()));
        }
        Err(e) => return (header, Err(StoreError::Io(e))),
    };
    let moved = match header.has_moved() {
        Ok(moved) => moved,
        Err(e) => return (header, Err(StoreError::from(e))),
    };
    if moved || after.identity() != gated {
        return (header, Err(crate::activity::replaced()));
    }
    match crate::activity::identity_at(orig_path) {
        Ok(id) if id != Some(gated) => return (header, Err(crate::activity::replaced())),
        Ok(_) => {}
        Err(e) => return (header, Err(e)),
    }
    if after != before {
        // Same store inode, not moved/replaced: a concurrent writer woke the
        // cold WAL store (creating `-wal`/`-shm` or updating metadata) during
        // the immutable read. Discard the stale read (whether Ok or torn Err)
        // and retry so the next pass takes the live WAL branch.
        return (header, Ok(ProbeStep::Contended));
    }
    match value {
        Ok(v) => (header, Ok(ProbeStep::Done(ProbeOutcome::Handled(v)))),
        Err(e) => (header, Err(e)),
    }
}

/// Drops after its store's connection (declared after `Store::conn`), on a
/// writable open: rings the store's watchers (watchers only, best effort,
/// and not counted as a commit) so a look that met the closer's EXCLUSIVE
/// lock always looks again even if another non-read-only reader reopened the
/// side files right after unlock.
#[derive(Debug, Default)]
pub(crate) struct CloseRing(Option<PathBuf>);

impl CloseRing {
    pub(crate) fn writable(path: &Path) -> Self {
        Self((!path.as_os_str().is_empty()).then(|| path.to_path_buf()))
    }
}

impl Drop for CloseRing {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            crate::wake::ring_watchers_closed(path);
        }
    }
}
