//! Bounded header access using the file SQLite already owns.

use std::path::Path;
use std::ptr::{self, NonNull};

use rusqlite::{Connection, Error, OpenFlags, Result, ffi};

/// A private-cache connection with bounded access to its SQLite-owned file.
///
/// A closed connection cannot be used to read the header.
///
/// ```compile_fail,E0382
/// use mdkg_coord_sqlite::sqlite_header::HeaderConnection;
/// use std::path::Path;
///
/// let connection = HeaderConnection::open_immutable(Path::new("snapshot.sqlite")).unwrap();
/// connection.close().unwrap();
/// connection.read_format_versions().unwrap();
/// ```
#[derive(Debug)]
pub struct HeaderConnection(Connection);

/// One bounded call on the main file SQLite owns ([`HeaderConnection::file`]).
enum FileCall<'a> {
    /// `xRead` of the two format bytes at offset 18.
    Versions(&'a mut [u8; 2]),
    /// `xLock` to this SQLite lock level.
    Lock(std::ffi::c_int),
    /// `xUnlock` to this SQLite lock level.
    Unlock(std::ffi::c_int),
    /// `SQLITE_FCNTL_HAS_MOVED`: whether the name now holds another file.
    HasMoved(&'a mut std::ffi::c_int),
    /// `xCheckReservedLock`: whether a writer holds RESERVED.
    Reserved(&'a mut std::ffi::c_int),
}

impl HeaderConnection {
    /// Open a live coordinator through SQLite's locking VFS, without a
    /// SQL read that could create WAL side files.
    pub(crate) fn open_read_only(path: &Path) -> Result<Self> {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .map(Self)
    }

    /// Open an immutable SQLite image. The caller establishes file stability.
    pub fn open_immutable(path: &Path) -> Result<Self> {
        Connection::open_with_flags(
            crate::snapshot::file_uri(path, "mode=ro&immutable=1"),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE,
        )
        .map(Self)
    }

    pub fn connection(&self) -> &Connection {
        &self.0
    }

    pub(crate) fn into_connection(self) -> Connection {
        self.0
    }

    pub(crate) fn from_connection(conn: Connection) -> Self {
        Self(conn)
    }

    pub fn close(self) -> Result<()> {
        self.0.close().map_err(|(_, error)| error)
    }

    /// Read the main file's on-disk write and read format bytes in that order.
    pub fn read_format_versions(&self) -> Result<[u8; 2]> {
        let mut versions = [0; 2];
        self.file(FileCall::Versions(&mut versions))?;
        Ok(versions)
    }

    /// Take SQLite's SHARED lock on the main file through SQLite's own
    /// handle, so SQLite's per-inode lock table counts it with every other
    /// connection of this process: a WAL close then can't take the
    /// EXCLUSIVE lock it deletes the -wal under, here or in another
    /// process. An immutable connection's pager takes no lock
    /// of its own, so this one is held until [`HeaderConnection::unlock`]
    /// or the close. `SQLITE_BUSY` when a PENDING or EXCLUSIVE holder
    /// refuses it; it never waits.
    pub(crate) fn lock_shared(&self) -> Result<()> {
        self.file(FileCall::Lock(ffi::SQLITE_LOCK_SHARED))
    }

    /// Release the lock [`HeaderConnection::lock_shared`] took.
    pub(crate) fn unlock(&self) -> Result<()> {
        self.file(FileCall::Unlock(ffi::SQLITE_LOCK_NONE))
    }

    /// Whether a writer holds RESERVED on the main file: SQLite's own test
    /// before it calls a rollback journal hot. Asked through this handle
    /// (`xCheckReservedLock`): on unix, true when this process's inode lock
    /// table is above SHARED (SQLite 3.51 raises it there only from
    /// RESERVED; a hot-journal recovery from SHARED is refused without it),
    /// else an `F_GETLK` query of another process's lock on the RESERVED
    /// byte. It takes no database lock and does not wait for the writer's
    /// database lock; it takes SQLite's internal inode mutex only.
    pub(crate) fn reserved_held(&self) -> Result<bool> {
        let mut held = 0;
        self.file(FileCall::Reserved(&mut held))?;
        Ok(held != 0)
    }

    /// Whether the path this connection opened now names another file, or
    /// none (`SQLITE_FCNTL_HAS_MOVED`), read through SQLite's own handle:
    /// no descriptor is opened, so no POSIX lock of this process drops.
    pub(crate) fn has_moved(&self) -> Result<bool> {
        Self::connection_has_moved(&self.0)
    }

    /// [`HeaderConnection::has_moved`] for any private-cache SQLite connection
    /// opened by the coordinator (binds a strict open to the locked
    /// file before its first SQL read).
    pub(crate) fn connection_has_moved(conn: &Connection) -> Result<bool> {
        let mut moved = 0;
        Self::file_on(conn, FileCall::HasMoved(&mut moved))?;
        Ok(moved != 0)
    }

    /// The one bounded call `call` names on the main file SQLite owns.
    fn file(&self, call: FileCall<'_>) -> Result<()> {
        Self::file_on(&self.0, call)
    }

    fn file_on(conn: &Connection, call: FileCall<'_>) -> Result<()> {
        struct MainFile<'conn> {
            file: NonNull<ffi::sqlite3_file>,
            _connection: &'conn Connection,
        }

        let sqlite_error = |code| Error::SqliteFailure(ffi::Error::new(code), None);
        #[allow(
            unsafe_code,
            reason = "bounded SQLite-owned header read, plus xLock, xUnlock, \
                      xCheckReservedLock and SQLITE_FCNTL_HAS_MOVED through the \
                      same checked pointer"
        )]
        // SAFETY: HeaderConnection opens this non-Sync connection with a private cache,
        // so no other connection shares its pager. MainFile borrows it, preventing close
        // while SQLite and its VFS own the file and method table. We check the returned
        // pointers and callbacks, lend xRead two writable bytes and the file control one
        // writable int for their synchronous calls, as xCheckReservedLock its one
        // writable int, pass xLock and xUnlock only SQLite's own lock levels, and
        // neither close nor return the file pointer.
        let rc = unsafe {
            if let FileCall::HasMoved(moved) = call {
                ffi::sqlite3_file_control(
                    conn.handle(),
                    c"main".as_ptr(),
                    ffi::SQLITE_FCNTL_HAS_MOVED,
                    ptr::from_mut(moved).cast(),
                )
            } else {
                let mut file = ptr::null_mut::<ffi::sqlite3_file>();
                let rc = ffi::sqlite3_file_control(
                    conn.handle(),
                    c"main".as_ptr(),
                    ffi::SQLITE_FCNTL_FILE_POINTER,
                    ptr::from_mut(&mut file).cast(),
                );
                if rc != ffi::SQLITE_OK {
                    return Err(sqlite_error(rc));
                }
                let file = MainFile {
                    file: NonNull::new(file).ok_or_else(|| sqlite_error(ffi::SQLITE_NOTFOUND))?,
                    _connection: conn,
                };
                let methods = (*file.file.as_ptr())
                    .pMethods
                    .as_ref()
                    .ok_or_else(|| sqlite_error(ffi::SQLITE_NOTFOUND))?;
                let missing = || sqlite_error(ffi::SQLITE_NOTFOUND);
                match call {
                    FileCall::Versions(versions) => methods.xRead.ok_or_else(missing)?(
                        file.file.as_ptr(),
                        versions.as_mut_ptr().cast(),
                        2,
                        18,
                    ),
                    FileCall::Lock(level) => {
                        methods.xLock.ok_or_else(missing)?(file.file.as_ptr(), level)
                    }
                    FileCall::Unlock(level) => {
                        methods.xUnlock.ok_or_else(missing)?(file.file.as_ptr(), level)
                    }
                    FileCall::Reserved(held) => methods.xCheckReservedLock.ok_or_else(missing)?(
                        file.file.as_ptr(),
                        ptr::from_mut(held),
                    ),
                    FileCall::HasMoved(_) => ffi::SQLITE_MISUSE,
                }
            }
        };
        if rc != ffi::SQLITE_OK {
            return Err(sqlite_error(rc));
        }
        Ok(())
    }
}
