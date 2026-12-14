//! WAL side-file checks for a strict read-only coordinator open.
use std::{fs::File, path::Path};

use rusqlite::{Connection, OpenFlags};

use super::{
    Ms, READ_IDLE_WAL, READ_WOULD_CREATE, STRAY_WAL_SIDE, StoreError, Upgrade, current_ttl,
    durable_settings, read_only_error, side_path, upgrade_of,
};
use crate::sqlite_header::HeaderConnection;

const MOVED_UNDER_LOCK: &str = "mdkg: coordinator file moved under the look's lock";

/// Fails before any SQLite read when `lock` (a look's SHARED-locked handle)
/// or a newly opened `conn` no longer names the locked file.
pub(super) fn check_not_moved(
    lock: Option<&HeaderConnection>,
    conn: Option<&Connection>,
) -> rusqlite::Result<()> {
    let Some(lock) = lock else {
        return Ok(());
    };
    if lock.has_moved()?
        || conn.is_some_and(|c| HeaderConnection::connection_has_moved(c).unwrap_or(true))
    {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some(MOVED_UNDER_LOCK.to_owned()),
        ));
    }
    Ok(())
}

pub(super) fn is_moved(err: &rusqlite::Error) -> bool {
    matches!(err, rusqlite::Error::SqliteFailure(_, Some(msg)) if msg == MOVED_UNDER_LOCK)
}

/// Opens `path` for `open_durable_wait`, checking `lock` before the first SQL
/// read so a replacement inode is never read (or given side files) without its
/// lock held.
pub(super) fn open_checked(
    path: &Path,
    flags: OpenFlags,
    readonly_shm: bool,
    wait: std::time::Duration,
    has_sides: bool,
    lock: Option<&HeaderConnection>,
) -> rusqlite::Result<Connection> {
    let extra = if lock.is_some() {
        OpenFlags::SQLITE_OPEN_NOFOLLOW
    } else {
        OpenFlags::empty()
    };
    let conn = if readonly_shm {
        Connection::open_with_flags(
            crate::snapshot::file_uri(path, "readonly_shm=1"),
            flags | extra | OpenFlags::SQLITE_OPEN_URI,
        )?
    } else {
        Connection::open_with_flags(path, flags | extra)?
    };
    check_not_moved(lock, Some(&conn))?;
    // Before anything else touches the file: every statement after this waits
    // for a busy store instead of failing at once.
    conn.busy_timeout(wait)?;
    durable_settings(&conn)?;
    #[cfg(test)]
    if lock.is_some() {
        crate::idle_look::trace::at(crate::idle_look::trace::Point::BeforeFirstRead);
    }
    if has_sides {
        // Re-check right before SQLite's first read (the statement that opens
        // -wal/-shm) so any replacement during setup aborts before SQLite ever
        // touches a side file.
        check_not_moved(lock, Some(&conn))?;
        // SQLite opens the side files at a connection's first read: read the
        // schema cookie here, so that has happened.
        conn.query_row("PRAGMA schema_version", [], |_| Ok(()))?;
    }
    Ok(conn)
}

/// A side file that appeared during a strict read: the store's path and
/// which one.
pub type SideFileCreated = (std::path::PathBuf, &'static str);

thread_local! {
    pub(super) static SIDE_FILES_CREATED: std::cell::RefCell<Vec<SideFileCreated>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn note_side_file_created(path: &Path, end: &'static str) {
    let created = (path.to_path_buf(), end);
    SIDE_FILES_CREATED.with(|all| {
        let mut all = all.borrow_mut();
        if !all.contains(&created) {
            all.push(created);
        }
    });
}

pub(super) fn record_created_sides(path: &Path, before: &[(&'static str, SideIdentity); 2]) {
    for (end, was) in before {
        if let Ok(now) = side_identity(&side_path(path, end))
            && now.0
            && now != *was
        {
            note_side_file_created(path, end);
        }
    }
}

/// The side files strict reads on this thread saw appear since the last
/// call, taken: a writer closed the store,
/// deleting them, between a read's check and its open, and the read made
/// new ones. Each interface reports them as warnings.
pub fn take_side_files_created() -> Vec<SideFileCreated> {
    SIDE_FILES_CREATED.with(|all| std::mem::take(&mut *all.borrow_mut()))
}

/// Validates an open read-only coordinator connection (non-empty schema, no
/// pending upgrade, current mail schema, and valid ttl). Shared by
/// [`super::Store::open_read_only`] and the immutable idle read path.
pub(crate) fn validate_read_only_connection(conn: &Connection) -> Result<Option<Ms>, StoreError> {
    let read = || -> Result<Option<Ms>, StoreError> {
        let tx = conn.unchecked_transaction()?;
        if !tx.prepare("SELECT 1 FROM sqlite_master")?.exists([])? {
            tx.finish()?;
            return Ok(None);
        }
        if let Some((from, to)) = upgrade_of(&tx)? {
            return Err(StoreError::ReadUpgradeRequired { from, to });
        }
        let ttl = current_ttl(&tx)?;
        tx.finish()?;
        Ok(Some(ttl))
    };
    read().map_err(read_only_error)
}

/// Whether a file is there and, on Unix, its device and inode: a file
/// deleted and made again reads as another. Linux file systems hand a freed
/// inode number out again at once, so the WAL is held open across the
/// strict read's window ([`hold_wal`]); a deleted file held open keeps its
/// inode, and the new one gets another.
pub(super) type SideIdentity = (bool, Option<(u64, u64)>);

/// The store's WAL, opened for reading and held while a strict read's
/// open runs, or `None` when it isn't a plain file. Only the WAL: SQLite
/// keeps its locks on the -shm file, and closing a second handle to a
/// file drops every POSIX lock this process holds on it; the WAL takes
/// none. A -shm made again on the same inode in one clock tick isn't seen,
/// and the WAL's report covers the window.
pub(super) fn hold_wal(path: &Path) -> Option<File> {
    let wal = side_path(path, "-wal");
    std::fs::symlink_metadata(&wal)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    File::open(&wal).ok()
}

pub(super) fn side_identity(side: &Path) -> std::io::Result<SideIdentity> {
    match std::fs::symlink_metadata(side) {
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Ok((true, Some((meta.dev(), meta.ino()))))
            }
            #[cfg(not(unix))]
            {
                let _ = meta;
                Ok((true, None))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((false, None)),
        Err(error) => Err(error),
    }
}

/// For a strict read of the store at `path`: its two side files'
/// identities when both exist, `None` in rollback mode, or a typed
/// failure distinguishing an idle WAL from a single missing side file.
/// Reads the main file's format bytes through SQLite's own descriptor.
///
/// A rollback-mode store with a `-wal` or `-shm` beside it is refused
/// ([`StoreError::StrayWalPair`]) before anything opens it, on every
/// filesystem: SQLite would read a `-wal`'s old frames over the store, and
/// make a `-shm` for it. This read holds no SQLite lock, so
/// the format is read again after the side files are looked at: a writer
/// switching the store to WAL writes the header before it makes either
/// side file, so a header still in rollback mode then means the file was
/// beside a rollback-mode store, and one now in WAL mode is read as WAL.
fn strict_read_sides_on(
    path: &Path,
    probe: &HeaderConnection,
) -> rusqlite::Result<Option<[(&'static str, SideIdentity); 2]>> {
    if !probe.read_format_versions()?.contains(&2) {
        let side = super::wal_side_present(path).map_err(|e| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(e.to_string()),
            )
        })?;
        if !side {
            return Ok(None);
        }
        if !probe.read_format_versions()?.contains(&2) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
                Some(STRAY_WAL_SIDE.to_owned()),
            ));
        }
    }
    wal_sides(path).map(Some)
}

pub(super) fn strict_read_sides(
    path: &Path,
    lock: Option<&HeaderConnection>,
) -> rusqlite::Result<Option<[(&'static str, SideIdentity); 2]>> {
    if let Some(lock) = lock {
        return strict_read_sides_on(path, lock);
    }
    crate::snapshot::with_source_gate(path, || {
        let probe = crate::sqlite_header::HeaderConnection::open_read_only(path)?;
        strict_read_sides_on(path, &probe)
    })
    .map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::WouldBlock {
            rusqlite::ffi::SQLITE_BUSY
        } else {
            rusqlite::ffi::SQLITE_CANTOPEN
        };
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), Some(error.to_string()))
    })?
}

/// Closing `conn` won't checkpoint the store: a probe's close never folds
/// in a WAL another process left.
pub(super) fn no_ckpt_on_close(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
}

pub(super) fn wal_sides(path: &Path) -> rusqlite::Result<[(&'static str, SideIdentity); 2]> {
    let side = |end| {
        side_identity(&side_path(path, end))
            .map(|id| (end, id))
            .map_err(|e| {
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                    Some(e.to_string()),
                )
            })
    };
    let sides = [side("-wal")?, side("-shm")?];
    if sides.iter().all(|(_, (there, _))| !there) {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            Some(READ_IDLE_WAL.to_owned()),
        ));
    }
    match sides.iter().find(|(_, (there, _))| !there) {
        Some((missing, _)) => Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            Some(format!("{READ_WOULD_CREATE}{missing}")),
        )),
        None => Ok(sides),
    }
}

impl super::Store {
    /// Check the writer's upgrade policy before preparing other files.
    /// The actual open still checks again under the write lock.
    pub fn preflight_upgrade(path: &Path) -> Result<(), StoreError> {
        let upgrade = Upgrade::in_force();
        crate::managed::fence(path)?;
        let managed = upgrade == Upgrade::Standalone && crate::managed::store_managed(path)?;
        // Even an allowed upgrade cannot open a newer schema.
        if let Some((from, to)) = probe_upgrade(path)?
            && let Some(error) = upgrade.refusal(managed, from, to)
        {
            return Err(error);
        }
        Ok(())
    }

    /// Runs `read` on a validated read-only [`Store`](super::Store) without
    /// creating, upgrading, or adding WAL/SHM side files to a cold idle WAL
    /// store.
    ///
    /// On a cold idle WAL store, `read` executes on an immutable connection
    /// opened under the probe's lock (so even a current-schema store stays
    /// completely sidecar-free). On an active live WAL store, `read` runs under the held
    /// SHARED lock. `read` may run more than once on contention (for example
    /// when a writer wakes a cold WAL store mid-read), so callers must reset
    /// any captured per-attempt state at the start of `read`. Returns
    /// `Ok(None)` when the store file is absent or empty.
    pub fn with_read_only<T>(
        path: &Path,
        read: impl FnMut(&mut Self) -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        Self::with_read_only_inner(path, false, read)
    }

    /// Like [`Self::with_read_only`], but also uses the locked immutable
    /// snapshot probe when store writes are forbidden (`--read-only` /
    /// `OpenOptions::read_only`), so explicit read-only snapshot reads on a
    /// cold WAL store succeed with zero `-wal`/`-shm` sidecars created instead
    /// of returning [`StoreError::ReadIdleWal`].
    pub fn with_read_only_snapshot<T>(
        path: &Path,
        read: impl FnMut(&mut Self) -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        Self::with_read_only_inner(path, true, read)
    }

    fn with_read_only_inner<T>(
        path: &Path,
        allow_idle_when_forbidden: bool,
        read: impl FnMut(&mut Self) -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        super::count_read_only_open();
        let read = std::cell::RefCell::new(read);
        if allow_idle_when_forbidden || !super::store_writes_forbidden() {
            let mut read_immutable =
                |conn: rusqlite::Connection,
                 gated: (u64, u64)|
                 -> (rusqlite::Connection, Result<Option<T>, StoreError>) {
                    let ttl = match validate_read_only_connection(&conn) {
                        Ok(Some(ttl)) => ttl,
                        Ok(None) => return (conn, Ok(None)),
                        Err(e) => return (conn, Err(e)),
                    };
                    let mut store = Self {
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
                    };
                    let res = (read.borrow_mut())(&mut store).map(Some);
                    (store.conn, res)
                };
            let mut live = |canonical: &Path,
                            hdr: &crate::sqlite_header::HeaderConnection,
                            gated: (u64, u64)|
             -> Result<Option<T>, StoreError> {
                let Some(conn) = Self::open_raw_read_only_locked(canonical, Some(hdr))? else {
                    return Ok(None);
                };
                if crate::activity::identity_at(path)? != Some(gated) {
                    return Err(crate::activity::replaced());
                }
                let Some(ttl) = validate_read_only_connection(&conn)? else {
                    return Ok(None);
                };
                let mut store = Self {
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
                };
                (read.borrow_mut())(&mut store).map(Some)
            };
            match crate::idle_look::probe_idle_wal_or_live_owned(
                path,
                &mut read_immutable,
                &mut live,
            )? {
                crate::idle_look::ProbeOutcome::Handled(probed) => return Ok(probed),
                crate::idle_look::ProbeOutcome::Absent => return Ok(None),
                crate::idle_look::ProbeOutcome::NormalOpen => {}
            }
        }
        let super::ReadOnlyOpen::Open(mut store) = Self::read_only_uncounted(path, None, false)?
        else {
            return Ok(None);
        };
        (read.borrow_mut())(&mut store).map(Some)
    }

    /// Runs `read` on a read-only raw connection without version validation,
    /// avoiding WAL/SHM side-file creation on a cold idle WAL store whenever
    /// POSIX locking permits a race-safe immutable probe. `read` may run more
    /// than once on contention, so callers must reset any captured per-attempt
    /// state at the start of `read`.
    pub fn with_raw_read_only<T>(
        path: &Path,
        read: impl FnMut(&rusqlite::Connection) -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        let read = std::cell::RefCell::new(read);
        if !super::store_writes_forbidden() {
            let mut read_immutable =
                |conn: &rusqlite::Connection, _: (u64, u64)| -> Result<Option<T>, StoreError> {
                    if !conn.prepare("SELECT 1 FROM sqlite_master")?.exists([])? {
                        return Ok(None);
                    }
                    (read.borrow_mut())(conn).map(Some)
                };
            let mut live = |canonical: &Path,
                            lock: &crate::sqlite_header::HeaderConnection,
                            _: (u64, u64)|
             -> Result<Option<T>, StoreError> {
                let Some(conn) = Self::open_raw_read_only_locked(canonical, Some(lock))? else {
                    return Ok(None);
                };
                (read.borrow_mut())(&conn).map(Some)
            };
            match crate::idle_look::probe_idle_wal_or_live(path, &mut read_immutable, &mut live)? {
                crate::idle_look::ProbeOutcome::Handled(probed) => return Ok(probed),
                crate::idle_look::ProbeOutcome::Absent => return Ok(None),
                crate::idle_look::ProbeOutcome::NormalOpen => {}
            }
        }
        let Some(conn) = Self::open_raw_read_only(path)? else {
            return Ok(None);
        };
        (read.borrow_mut())(&conn).map(Some)
    }

    /// Scoped, non-creating check for whether `mailbox` has any unacked
    /// non-receipt mail, using [`Store::with_raw_read_only`] so a cold current
    /// or older WAL store is read immutably without creating `-wal`/`-shm`
    /// sidecars. Returns `Ok(None)` when the store file is absent.
    pub fn has_unacked_read_only(path: &Path, mailbox: &str) -> Result<Option<bool>, StoreError> {
        Self::with_raw_read_only(path, |conn| {
            super::check_mail_schema(conn)?;
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM msg_deliveries d
                 JOIN msg_messages m ON m.seq = d.seq
                 WHERE d.mailbox = ?1 AND d.state = 'delivered' AND m.kind != 'receipt'",
                rusqlite::params![mailbox],
                |r| r.get(0),
            )?;
            Ok(n > 0)
        })
    }
}

/// Checks whether the store at `path` would be upgraded if opened for writing,
/// without creating WAL/SHM side files on a cold idle WAL store.
pub(super) fn probe_upgrade(path: &Path) -> Result<Option<(String, String)>, StoreError> {
    #[cfg(test)]
    super::PROBES.with(|n| n.set(n.get() + 1));
    if !super::store_file_present(path)? {
        return Ok(None);
    }
    if !super::store_writes_forbidden() {
        let live = |canonical: &Path,
                    lock: &HeaderConnection,
                    _: (u64, u64)|
         -> Result<Option<(String, String)>, StoreError> {
            let probe = super::open_durable_wait(
                canonical,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                super::READ_BUSY_WAIT,
                Some(lock),
            )?;
            no_ckpt_on_close(&probe)?;
            upgrade_of(&probe)
        };
        match crate::idle_look::probe_idle_wal_or_live(path, |conn, _| upgrade_of(conn), live)
            .map_err(read_only_error)
        {
            Ok(crate::idle_look::ProbeOutcome::Handled(found)) => return Ok(found),
            Ok(crate::idle_look::ProbeOutcome::Absent) => return Ok(None),
            Ok(crate::idle_look::ProbeOutcome::NormalOpen) => {}
            Err(StoreError::ReadRecoveryRequired(_) | StoreError::ReadWouldCreate(_)) => {
                return super::probe_recovered_copy(path);
            }
            // Every other refusal stands, before the writer opens anything:
            // among them a stray pair beside a rollback-mode store
            // ([`StoreError::StrayWalPair`]), which isn't crash recovery. A
            // recovery copy would copy its suspect `-wal` and open it over
            // the copied store.
            Err(e) => return Err(e),
        }
    }
    let probe = |flags: OpenFlags| -> Result<Option<(String, String)>, StoreError> {
        let probe = super::open_durable(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        no_ckpt_on_close(&probe)?;
        upgrade_of(&probe)
    };
    match probe(OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(read_only_error) {
        // A crashed writer's hot rollback journal (a store a restore left
        // in rollback mode) needs a writer to roll it back.
        Err(StoreError::ReadRecoveryRequired(_)) => super::probe_recovered_copy(path),
        other => other,
    }
}

/// The versions the store at `path` holds, as a label (`3+msg5`), to
/// compare with [`super::build_label`]; `None` for a store that doesn't exist
/// yet or has no schema. Read only, as [`check_on_open`] reads, and never
/// through a writer: a hot rollback journal is an error here.
pub fn stored_label(path: &Path) -> Result<Option<String>, StoreError> {
    if !super::store_file_present(path)? {
        return Ok(None);
    }
    let read = |conn: &Connection| -> Result<Option<String>, StoreError> {
        let Some(schema) = super::meta(conn, "schema")? else {
            return Ok(None);
        };
        Ok(Some(super::label(
            &schema,
            super::meta(conn, "msg_schema")?.as_deref(),
        )))
    };
    if !super::store_writes_forbidden() {
        let live = |canonical: &Path,
                    lock: &HeaderConnection,
                    _: (u64, u64)|
         -> Result<Option<String>, StoreError> {
            let probe = super::open_durable_wait(
                canonical,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                super::READ_BUSY_WAIT,
                Some(lock),
            )?;
            no_ckpt_on_close(&probe)?;
            read(&probe)
        };
        match crate::idle_look::probe_idle_wal_or_live(path, |conn, _| read(conn), live)? {
            crate::idle_look::ProbeOutcome::Handled(found) => return Ok(found),
            crate::idle_look::ProbeOutcome::Absent => return Ok(None),
            crate::idle_look::ProbeOutcome::NormalOpen => {}
        }
    }
    let probe = super::open_durable(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    no_ckpt_on_close(&probe)?;
    read(&probe)
}

/// The checks of opening a graph, on one read-only connection that
/// doesn't checkpoint when it closes, in one read transaction.
pub fn check_on_open(path: &Path) -> Result<super::OpenCheck, StoreError> {
    let nothing = super::OpenCheck {
        label: None,
        upgrade: None,
        checked: None,
    };
    let check_conn =
        |conn: &Connection, before: Option<(u64, u64)>| -> Result<super::OpenCheck, StoreError> {
            let tx = conn.unchecked_transaction()?;
            let upgrade = upgrade_of(&tx)?;
            let Some(schema) = super::meta(&tx, "schema")? else {
                return Ok(nothing.clone());
            };
            let label = Some(super::label(
                &schema,
                super::meta(&tx, "msg_schema")?.as_deref(),
            ));
            if upgrade.is_some() {
                return Ok(super::OpenCheck {
                    label,
                    upgrade,
                    checked: None,
                });
            }
            if crate::activity::identity_at(path)? != before {
                return Err(crate::activity::replaced());
            }
            current_ttl(&tx)?;
            tx.finish()?;
            Ok(super::OpenCheck {
                label,
                upgrade,
                checked: before.map(super::CheckedStore),
            })
        };
    let read = || -> Result<super::OpenCheck, StoreError> {
        if !super::store_file_present(path)? {
            return Ok(nothing.clone());
        }
        if !super::store_writes_forbidden() {
            let live = |canonical: &Path,
                        lock: &HeaderConnection,
                        gated: (u64, u64)|
             -> Result<super::OpenCheck, StoreError> {
                let conn = super::open_durable_wait(
                    canonical,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    super::READ_BUSY_WAIT,
                    Some(lock),
                )?;
                no_ckpt_on_close(&conn)?;
                check_conn(&conn, Some(gated))
            };
            match crate::idle_look::probe_idle_wal_or_live(
                path,
                |conn, gated| check_conn(conn, Some(gated)),
                live,
            )? {
                crate::idle_look::ProbeOutcome::Handled(found) => return Ok(found),
                crate::idle_look::ProbeOutcome::Absent => return Ok(nothing.clone()),
                crate::idle_look::ProbeOutcome::NormalOpen => {}
            }
        }
        let before = crate::activity::identity_at(path)?;
        let conn = super::open_durable(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        no_ckpt_on_close(&conn)?;
        check_conn(&conn, before)
    };
    read().map_err(read_only_error)
}
