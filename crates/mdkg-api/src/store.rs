//! Store errors as the kernel reports them.

use std::path::Path;

use mdkg_coord_sqlite::git;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;

/// The store, its errors and labels, the switches that hold its upgrades
/// and writes, and where it lives, for a launcher that opens it or names
/// its types (mdkg-run's turn receipts, supervisors and tests). Defined
/// once, in the store; this is the one place mdkg-api exposes them, so a
/// launcher names them from here (RUNWAKE).
pub use mdkg_coord_sqlite::git::{store_in, store_path};
pub use mdkg_coord_sqlite::{
    ActivityCursor, ActivitySnapshot, Completion, DEFAULT_TTL_MS, Store, StoreError, build_label,
    completions_for_receipt, store_upgrade_switch, store_upgrades_allowed, store_writes_forbidden,
    stored_label,
};

/// Available unprivileged bytes on the filesystem that will hold the database.
pub(crate) fn available_bytes(root: &Path) -> Result<u64, GraphError> {
    let path = store_path(root).map_err(git_error)?;
    let dir = path
        .parent()
        .ok_or_else(|| git_error(std::io::Error::other("missing store parent")))?;
    let stat = match rustix::fs::statvfs(dir) {
        Err(rustix::io::Errno::NOENT) => rustix::fs::statvfs(
            dir.parent()
                .ok_or_else(|| git_error(std::io::Error::other("missing git common directory")))?,
        ),
        result => result,
    }
    .map_err(|e| {
        GraphError::failure(
            Code::CoordStoreFailed,
            format!("cannot inspect store filesystem: {e}"),
        )
    })?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

pub(crate) fn disk_full() -> GraphError {
    GraphError::new(
        mdkg_graph::ErrorKind::Unavailable,
        Diagnostic::error(
            Code::StoreDiskFull,
            "insufficient space on the coordinator filesystem",
        ),
    )
}

thread_local! {
    static PEER_DISK: std::cell::RefCell<Option<(std::path::PathBuf, u64)>> = const { std::cell::RefCell::new(None) };
}

/// Supply the filesystem for SQLite errors that carry only an extended result code.
pub fn with_peer_disk<T>(root: &Path, reserve: u64, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<(std::path::PathBuf, u64)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PEER_DISK.replace(self.0.take());
        }
    }
    let _restore = Restore(PEER_DISK.replace(Some((root.to_owned(), reserve))));
    run()
}

fn is_full(error: &StoreError, root: Option<&Path>) -> bool {
    use rusqlite::ffi;
    match error {
        StoreError::Io(e) => {
            e.kind() == std::io::ErrorKind::StorageFull
                || e.raw_os_error().is_some_and(|n| {
                    n == rustix::io::Errno::NOSPC.raw_os_error()
                        || n == rustix::io::Errno::DQUOT.raw_os_error()
                })
        }
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => match e.extended_code {
            ffi::SQLITE_FULL => true,
            ffi::SQLITE_IOERR_WRITE
            | ffi::SQLITE_IOERR_FSYNC
            | ffi::SQLITE_IOERR_SHMSIZE
            | ffi::SQLITE_IOERR_TRUNCATE => PEER_DISK.with_borrow(|scope| {
                let context = scope
                    .as_ref()
                    .map(|(path, n)| (path.as_path(), (*n).max(4096)))
                    .or(root.map(|p| (p, 4096)));
                context.is_some_and(|(p, n)| available_bytes(p).is_ok_and(|b| b < n))
            }),
            _ => false,
        },
        _ => false,
    }
}

pub fn store_error(e: mdkg_coord_sqlite::StoreError) -> GraphError {
    store_error_in(e, None)
}

/// Whether the store file at `path` exists but holds no coordinator: no
/// schema (an empty file, one cut short, or one never finished), and no
/// write-ahead log an open could recover one from. Read only: it opens
/// nothing for writing, so a read never initializes a store that lost its
/// records (READYHOLD F2). `false` when there's no file.
pub fn uninitialized(path: &Path) -> Result<bool, StoreError> {
    if !path.try_exists()? {
        return Ok(false);
    }
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    match std::fs::metadata(&wal) {
        Ok(m) if m.len() > 0 => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(mdkg_coord_sqlite::stored_label(path)?.is_none())
}

/// The refusal a read gives for an [`uninitialized`] store: it isn't
/// initialized by a read, since its records may be lost.
pub(crate) fn uninitialized_error(path: &Path) -> GraphError {
    GraphError::failure(
        Code::CoordStoreFailed,
        "the coordinator store holds no schema: it's empty or was cut short, so its records \
         may be lost; a read doesn't make it again",
    )
    .with_hint(format!(
        "`{BIN} store list` lists the copies to restore from; the store is {}",
        path.display()
    ))
}

/// Keep the reason opening failed until the caller decides whether an
/// authority leg can still run. Only local access failures may be carried
/// into that call; format, integrity, recovery and write refusals stop it.
#[derive(Debug)]
pub(crate) enum OpenFailure {
    Unavailable(GraphError),
    Refused(GraphError),
}

impl OpenFailure {
    pub(crate) fn new(error: StoreError, root: Option<&Path>) -> Self {
        Self::mapped(error, |error| diagnostic(error, root))
    }

    pub(crate) fn mapped(
        error: StoreError,
        diagnostic: impl FnOnce(StoreError) -> GraphError,
    ) -> Self {
        let unavailable = match &error {
            StoreError::Io(_) => true,
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(code, _)) => {
                // check_on_open normally gives recovery its own variant.
                // Keep even an unnormalised SQLite recovery refusal here.
                !matches!(
                    code.extended_code,
                    rusqlite::ffi::SQLITE_READONLY_RECOVERY
                        | rusqlite::ffi::SQLITE_READONLY_ROLLBACK
                        | rusqlite::ffi::SQLITE_BUSY_RECOVERY
                ) && matches!(
                    code.code,
                    rusqlite::ErrorCode::CannotOpen
                        | rusqlite::ErrorCode::PermissionDenied
                        | rusqlite::ErrorCode::ReadOnly
                        | rusqlite::ErrorCode::DatabaseBusy
                        | rusqlite::ErrorCode::DatabaseLocked
                )
            }
            _ => false,
        };
        let diagnostic = diagnostic(error);
        if unavailable && diagnostic.code() != Code::StoreDiskFull {
            Self::Unavailable(diagnostic)
        } else {
            Self::Refused(diagnostic)
        }
    }

    pub(crate) fn into_error(self) -> GraphError {
        match self {
            Self::Unavailable(error) | Self::Refused(error) => error,
        }
    }
}

/// [`store_error`] for the store a read with `--root root` opened
/// (the CLI's `Repo::command_root`). A read that finds the store needs an upgrade or
/// crash recovery left it unchanged, in every mode; under --read-only that
/// is a refused write (`store.read_only`), as the flag documents.
///
/// Store errors name no command (#17360): the instruction is only in this
/// hint, which says what must happen and where, not a command to copy. A
/// copied command would run in the current folder's repository, and with
/// whatever build answers to the name, which needn't be one that can
/// upgrade this store (#17297). It names the graph root, not the git
/// checkout, since a graph may sit in a folder inside it (#17326), and
/// `the same --root` when the caller doesn't know it. `status` never
/// writes, so it is named as not enough.
pub fn store_error_in(e: mdkg_coord_sqlite::StoreError, root: Option<&Path>) -> GraphError {
    OpenFailure::new(e, root).into_error()
}

fn diagnostic(e: StoreError, root: Option<&Path>) -> GraphError {
    if is_full(&e, root) {
        return disk_full();
    }
    let read_only = mdkg_coord_sqlite::store_writes_forbidden();
    let place = root.map_or_else(
        || "the same --root".to_string(),
        |root| format!("--root {}", root.display()),
    );
    let (without, again) = if read_only {
        (" and without --read-only", "read with --read-only again")
    } else {
        ("", "retry this read")
    };
    let writer = match &e {
        mdkg_coord_sqlite::StoreError::ReadUpgradeRequired { .. } => Some(format!(
            "this store needs an upgrade (it is copied first), which only a writing command \
             does: run one with {place}{without} (`renew`, not `status`), with the installed \
             build for this store, then {again}"
        )),
        mdkg_coord_sqlite::StoreError::ReadAbsent => Some(format!(
            "only a writing command creates the store: run one with {place}{without} (`msg \
             inbox`, not `status`), then {again}"
        )),
        mdkg_coord_sqlite::StoreError::ReadRecoveryRequired(_) => Some(format!(
            "this store needs crash recovery, which opening it for writing does (a newer or \
             older store is refused unchanged): run a writing command, such as `msg inbox`, \
             with {place}{without} (`status` and `holds` only read), then {again}"
        )),
        _ => None,
    };
    if let Some(hint) = writer {
        let error = if read_only {
            GraphError::usage(Code::StoreReadOnly, e.to_string())
        } else {
            GraphError::failure(Code::CoordStoreFailed, e.to_string())
        };
        return error.with_hint(hint);
    }
    if let Some(code) = match e {
        mdkg_coord_sqlite::StoreError::ReadIdleWal => Some(Code::StoreReadIdleWal),
        mdkg_coord_sqlite::StoreError::ReadWouldCreate(_) => Some(Code::StoreReadWouldCreate),
        _ => None,
    } {
        return GraphError::usage(code, e.to_string()).with_hint(
            "run it while mdkg is running in this repository (a supervisor or server holds the \
             store open), or without --read-only",
        );
    }
    if matches!(e, mdkg_coord_sqlite::StoreError::WritesForbidden) {
        return GraphError::usage(Code::StoreReadOnly, e.to_string()).with_hint(
            "run it without --read-only to let it write. The flag accepts `status`, `agents status`, \
             `holds --actor`, `show`, `list`, `search`, `goal next`, `context show`, `entry standing`, \
             `main contains`, `main receipt`, `main wave --dry-run`, `msg inbox`, `msg pending`, \
             `msg answered`, `msg digest`, `msg wait` and `msg thread`. A coordinator read can still \
             be refused if SQLite needs to create its `-wal` or `-shm` files",
        );
    }
    if matches!(e, mdkg_coord_sqlite::StoreError::UpgradeHeld { .. }) {
        return GraphError::failure(Code::StoreUpgradeRefused, e.to_string())
            .with_hint(UPGRADE_HELD_HINT);
    }
    if matches!(e, mdkg_coord_sqlite::StoreError::UpgradeManaged { .. }) {
        return GraphError::failure(Code::StoreUpgradeRefused, e.to_string())
            .with_hint(UPGRADE_MANAGED_HINT);
    }
    if matches!(e, mdkg_coord_sqlite::StoreError::Routed) {
        return GraphError::usage(Code::RemoteUnsupported, e.to_string()).with_hint(
            "run it on the machine that owns the graph's store, or remove this graph's reach from \
             <git common dir>/mdkg/config.local.json",
        );
    }
    if matches!(e, mdkg_coord_sqlite::StoreError::ManagedMarker(_)) {
        return GraphError::failure(Code::ConfigInvalid, e.to_string()).with_hint(format!(
            "set {} to true or false in <git common dir>/mdkg/{}, or remove it",
            mdkg_coord_sqlite::managed::MANAGED_KEY,
            mdkg_coord_sqlite::managed::LOCAL_CONFIG
        ));
    }
    let newer = matches!(e, mdkg_coord_sqlite::StoreError::Schema(_));
    let refused = matches!(e, mdkg_coord_sqlite::StoreError::UpgradeRefused { .. });
    let error = GraphError::failure(Code::CoordStoreFailed, e.to_string());
    if refused {
        error.with_hint(UPGRADE_REFUSED_HINT)
    } else if newer {
        error.with_hint(
            "a newer mdkg upgraded this store; use that build (see the release notes before reinstalling)",
        )
    } else {
        error
    }
}

/// The hint for an older store this caller didn't allow to be upgraded
/// (a linked host's default, [`mdkg_coord_sqlite::Upgrade::Refuse`]).
pub(crate) const UPGRADE_REFUSED_HINT: &str = "open it with upgrades allowed: a host's own \
     activation, or the mdkg CLI (an unmanaged store) or `--allow-store-upgrade`; it is copied \
     first";

/// The hint for an older store its machine marks managed
/// (`coordination.store.managed`): its host's activation upgrades it.
pub(crate) const UPGRADE_MANAGED_HINT: &str = "restart the service that manages this store, \
     then retry. To upgrade it yourself, pass `--allow-store-upgrade` (mdkg copies it first)";

/// The hint for an older store this process's host holds
/// (`MDKG_REFUSE_STORE_UPGRADE`): the host's activation upgrades it, never
/// a process it started, whatever its build or flags.
pub(crate) const UPGRADE_HELD_HINT: &str = "restart the service that manages this store so its \
     activation can upgrade it, then retry. This process cannot perform the upgrade";

pub fn git_error(e: std::io::Error) -> GraphError {
    GraphError::failure(Code::IoGitFailed, e.to_string())
}

/// The clone's store, opened one way for every caller (#14475): never past
/// a link to a store that isn't there, where SQLite would start an empty
/// one. [`upgrade_notices`] says what the open did. A store it creates
/// gets leases of `ttl_ms`, which the caller supplies. An older store is
/// upgraded only as the running call's graph options allow, or outside a
/// call as this process's policy does ([`mdkg_coord_sqlite::Upgrade::in_force`]).
pub fn open_for(top: &Path, ttl_ms: u64) -> Result<Store, GraphError> {
    let path = git::store_path(top).map_err(git_error)?;
    unreachable_store(&path)?;
    Store::open_for_repo(top, ttl_ms).map_err(|e| store_error_in(e, Some(top)))
}

/// A read may retain the normal store's maintenance writes when permitted,
/// or use the same guarded reader as an explicit read-only command.
#[derive(Debug)]
pub struct ReadStore {
    pub store: Store,
    /// False after write access was denied. The reader purges no bodies;
    /// callers must also skip shown marks and report the skipped writes.
    pub writable: bool,
}

/// Opens for a read with best-effort maintenance. Only a write-access
/// refusal permits a read-only retry; corruption, locks and incompatible
/// schemas still fail. The retry creates, upgrades and recovers nothing.
/// Explicit writes must use [`open_for`] instead.
pub fn open_for_read(top: &Path, ttl_ms: u64) -> Result<ReadStore, GraphError> {
    let path = git::store_path(top).map_err(git_error)?;
    unreachable_store(&path)?;
    match Store::open_for_repo(top, ttl_ms) {
        Ok(store) => Ok(ReadStore {
            store,
            writable: true,
        }),
        Err(error) if is_full(&error, Some(top)) => Err(disk_full()),
        Err(error) if write_access_denied(&error) => {
            let store = Store::open_read_only(&path)
                .map_err(|e| store_error_in(e, Some(top)))?
                .ok_or_else(|| store_error_in(error, Some(top)))?;
            Ok(ReadStore {
                store,
                writable: false,
            })
        }
        Err(error) => Err(store_error_in(error, Some(top))),
    }
}

/// Whether opening the store failed only because it refused write access.
pub(crate) fn write_access_denied(error: &mdkg_coord_sqlite::StoreError) -> bool {
    use mdkg_coord_sqlite::StoreError;
    match error {
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(code, _)) => matches!(
            code.code,
            rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::PermissionDenied
        ),
        StoreError::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ),
        _ => false,
    }
}

/// A successful read must say which normal writes it could not perform.
pub fn read_only_notice(skipped: &str) -> Diagnostic {
    Diagnostic::warning(
        Code::StoreReadOnly,
        format!(
            "the coordinator store is not writable; using a read-only handle; skipped {skipped}"
        ),
    )
    .with_hint("use a session with store write access to mark mail shown or change the store")
}

/// Says so when opening the store just upgraded it, with where the copy
/// of it as it was went; and when it just created it with a plain fsync
/// only (Terra #16506).
pub fn upgrade_notices(store: &Store) -> Vec<Diagnostic> {
    let mut notices = Vec::new();
    if store.created_weak() {
        notices.push(
            Diagnostic::warning(
                Code::CoordStoreWeakSync,
                format!(
                    "the coordinator store was created with a plain fsync only ({}=1): this file \
                     system refused the full sync barrier, so the guarantee is weaker",
                    mdkg_coord_sqlite::PLAIN_FSYNC_ENV
                ),
            )
            .with_hint("keep the repository's git folder on a local disk for the full guarantee"),
        );
    }
    if let Some(copy) = store.backup() {
        // The override's weaker guarantee, which the upgraded store also
        // records as `meta.upgrade_barrier` (Terra's code review #5973,
        // finding 5).
        let weak = if store.backup_weak() {
            format!(
                ", synced with a plain fsync only ({}=1), a weaker guarantee than the full barrier",
                mdkg_coord_sqlite::PLAIN_FSYNC_ENV
            )
        } else {
            String::new()
        };
        notices.push(
            Diagnostic::warning(
                Code::CoordStoreUpgraded,
                format!(
                    "the coordinator store was upgraded to this build's schema; a copy of it as it \
                     was is at {}{weak}",
                    copy.display()
                ),
            )
            .with_hint(format!(
                "older builds can't use it now; `{BIN} store restore <copy>` brings the copy \
                 back (stop every mdkg process first)"
            )),
        );
    }
    notices
}

/// A symlink whose target is gone.
pub fn dangling(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
        && !p.try_exists().unwrap_or(true)
}

/// Refuses a store path behind a dangling link (`mdkg/` or the store itself
/// pointing at a disk that isn't mounted): its store may be there.
pub fn unreachable_store(path: &Path) -> Result<(), GraphError> {
    if dangling(path) || path.parent().is_some_and(dangling) {
        return Err(GraphError::failure(
            Code::CoordStoreFailed,
            format!("the coordinator store {} can't be reached", path.display()),
        )
        .with_hint(
            "a link on the way to it dangles (a disk that isn't mounted?): restore its target",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord_sqlite::Upgrade;
    use rusqlite::{Connection, ffi};
    use std::path::PathBuf;

    #[test]
    fn capacity_errors_are_refused_before_fallback_and_unrelated_io_errors_stay_distinct() {
        let sql = |n| StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi::Error::new(n), None));
        for error in [
            sql(ffi::SQLITE_FULL),
            StoreError::Io(rustix::io::Errno::NOSPC.into()),
            StoreError::Io(rustix::io::Errno::DQUOT.into()),
        ] {
            let OpenFailure::Refused(refusal) = OpenFailure::new(error, None) else {
                panic!("unexpected fallback")
            };
            assert_eq!(refusal.code(), Code::StoreDiskFull);
            assert_eq!(refusal.exit_code(), 69);
        }
        for code in [
            ffi::SQLITE_IOERR_READ,
            ffi::SQLITE_IOERR_WRITE,
            ffi::SQLITE_IOERR_FSYNC,
            ffi::SQLITE_IOERR_SHMSIZE,
            ffi::SQLITE_IOERR_TRUNCATE,
        ] {
            assert_eq!(
                OpenFailure::new(sql(code), None).into_error().code(),
                Code::CoordStoreFailed
            );
        }
        let fixture = Fixture::new();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&fixture.0)
                .status()
                .unwrap()
                .success()
        );
        with_peer_disk(&fixture.0, u64::MAX, || {
            for code in [
                ffi::SQLITE_IOERR_WRITE,
                ffi::SQLITE_IOERR_FSYNC,
                ffi::SQLITE_IOERR_SHMSIZE,
                ffi::SQLITE_IOERR_TRUNCATE,
            ] {
                assert_eq!(store_error(sql(code)).code(), Code::StoreDiskFull);
            }
            assert_eq!(
                store_error(sql(ffi::SQLITE_IOERR_READ)).code(),
                Code::CoordStoreFailed
            );
        });
    }

    /// An upgrade the host's switch held is `store.upgrade_refused`, with
    /// the activation hint, from the one mapping and from a writable
    /// graph open's, which names an ordinary refused upgrade by its own
    /// code.
    #[test]
    fn a_held_upgrade_is_its_own_refusal_naming_the_activation() {
        let held = || StoreError::UpgradeHeld {
            from: "6+msg5".into(),
            to: "7+msg5".into(),
        };
        for error in [
            store_error_in(held(), None),
            crate::kernel::store_error(held(), Path::new("/repo")),
        ] {
            assert_eq!(error.diagnostic.code, Code::StoreUpgradeRefused);
            assert_eq!(error.diagnostic.hint.as_deref(), Some(UPGRADE_HELD_HINT));
            assert!(error.diagnostic.message.contains("6+msg5"));
        }
        let refused = crate::kernel::store_error(
            StoreError::UpgradeRefused {
                from: "6+msg5".into(),
                to: "7+msg5".into(),
            },
            Path::new("/repo"),
        );
        assert_eq!(refused.diagnostic.code, Code::CoordStoreUpgradeNeeded);
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-api-open-failure-{}",
                mdkg_format::Uuid7::now()
            ));
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join("coord.sqlite");
            drop(Store::open_with(&path, 1_000, Upgrade::Refuse).unwrap());
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("coord.sqlite")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_access_failure_can_be_carried_to_an_authority_leg() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let before = std::fs::read(fixture.path()).unwrap();
        std::fs::set_permissions(&fixture.0, std::fs::Permissions::from_mode(0o0)).unwrap();
        let result = mdkg_coord_sqlite::check_on_open(&fixture.path());
        std::fs::set_permissions(&fixture.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = result.unwrap_err();
        assert!(
            matches!(&error, StoreError::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
        );
        let message = error.to_string();
        let OpenFailure::Unavailable(error) = OpenFailure::new(error, Some(&fixture.0)) else {
            panic!("local access failure must remain available to the handler");
        };
        assert_eq!(error.diagnostic.code, Code::CoordStoreFailed);
        assert_eq!(error.diagnostic.message, message);
        assert_eq!(std::fs::read(fixture.path()).unwrap(), before);
    }

    #[test]
    fn schema_and_damaged_metadata_still_refuse_opening_without_writes() {
        let fixture = Fixture::new();
        let set = |key: &str, value: &str| {
            let conn = Connection::open(fixture.path()).unwrap();
            let old: String = conn
                .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .unwrap();
            conn.execute("UPDATE meta SET value = ?1 WHERE key = ?2", [value, key])
                .unwrap();
            old
        };
        for (key, value) in [("schema", "99"), ("msg_schema", "99"), ("ttl", "soon")] {
            let old = set(key, value);
            let before = std::fs::read(fixture.path()).unwrap();
            let error = mdkg_coord_sqlite::check_on_open(&fixture.path()).unwrap_err();
            assert!(matches!(
                error,
                StoreError::Schema(_) | StoreError::BadMeta(_)
            ));
            let message = error.to_string();
            let OpenFailure::Refused(error) = OpenFailure::new(error, Some(&fixture.0)) else {
                panic!("{key} must refuse opening before any authority handler");
            };
            assert_eq!(error.diagnostic.message, message);
            assert_eq!(std::fs::read(fixture.path()).unwrap(), before);
            set(key, &old);
        }
        let old = set("schema", "4");
        let before = std::fs::read(fixture.path()).unwrap();
        let error = Store::open_with(&fixture.path(), 1_000, Upgrade::Refuse).unwrap_err();
        assert!(matches!(error, StoreError::UpgradeRefused { .. }));
        assert!(matches!(
            OpenFailure::new(error, None),
            OpenFailure::Refused(_)
        ));
        assert_eq!(std::fs::read(fixture.path()).unwrap(), before);
        set("schema", &old);
    }

    #[test]
    fn a_hot_journal_stays_an_open_refusal_and_is_not_recovered() {
        let fixture = Fixture::new();
        let crashed = fixture.0.join("crashed.sqlite");
        let journal = fixture.0.join("crashed.sqlite-journal");
        {
            let conn = Connection::open(fixture.path()).unwrap();
            let _: String = conn
                .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
                .unwrap();
            conn.execute_batch("PRAGMA cache_size = 1; BEGIN IMMEDIATE;")
                .unwrap();
            let big = "x".repeat(4_000);
            for seq in 0..200 {
                conn.execute(
                    "INSERT INTO events (seq, event) VALUES (?1, ?2)",
                    rusqlite::params![seq, big],
                )
                .unwrap();
            }
            std::fs::copy(fixture.path(), &crashed).unwrap();
            std::fs::copy(fixture.0.join("coord.sqlite-journal"), &journal).unwrap();
            conn.execute_batch("ROLLBACK;").unwrap();
        }
        let before = (
            std::fs::read(&crashed).unwrap(),
            std::fs::read(&journal).unwrap(),
        );
        let error = mdkg_coord_sqlite::check_on_open(&crashed).unwrap_err();
        assert!(matches!(error, StoreError::ReadRecoveryRequired(_)));
        let message = error.to_string();
        let OpenFailure::Refused(error) = OpenFailure::new(error, Some(&fixture.0)) else {
            panic!("crash recovery must refuse at open");
        };
        assert_eq!(error.diagnostic.message, message);
        assert_eq!(
            (
                std::fs::read(&crashed).unwrap(),
                std::fs::read(&journal).unwrap()
            ),
            before
        );
    }

    #[test]
    fn sqlite_recovery_integrity_and_write_refusals_cannot_be_deferred() {
        for code in [
            ffi::SQLITE_READONLY_RECOVERY,
            ffi::SQLITE_READONLY_ROLLBACK,
            ffi::SQLITE_BUSY_RECOVERY,
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_NOTADB,
            ffi::SQLITE_IOERR,
        ] {
            let error =
                StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
            assert!(
                matches!(OpenFailure::new(error, None), OpenFailure::Refused(_)),
                "{code}"
            );
        }
        for error in [
            StoreError::WritesForbidden,
            StoreError::ReadWouldCreate("-wal"),
            StoreError::ReadAbsent,
            StoreError::ReadUpgradeRequired {
                from: "4".into(),
                to: "5".into(),
            },
            StoreError::Inconsistent {
                state_seq: 1,
                journal_seq: 2,
            },
            StoreError::ReplayDiverged(1),
            StoreError::SnapshotDiffers,
            StoreError::Backup("copy failed".into()),
            StoreError::Restore("refused".into()),
            StoreError::Log("chain failed".into()),
        ] {
            assert!(matches!(
                OpenFailure::new(error, None),
                OpenFailure::Refused(_)
            ));
        }
        for code in [
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_PERM,
            ffi::SQLITE_READONLY,
            ffi::SQLITE_BUSY,
            ffi::SQLITE_LOCKED,
        ] {
            let error =
                StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
            assert!(
                matches!(OpenFailure::new(error, None), OpenFailure::Unavailable(_)),
                "{code}"
            );
        }
    }
}
