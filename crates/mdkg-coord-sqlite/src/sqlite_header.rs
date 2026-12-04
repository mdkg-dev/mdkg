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

    pub fn close(self) -> Result<()> {
        self.0.close().map_err(|(_, error)| error)
    }

    /// Read the main file's on-disk write and read format bytes in that order.
    pub fn read_format_versions(&self) -> Result<[u8; 2]> {
        struct MainFile<'conn> {
            file: NonNull<ffi::sqlite3_file>,
            _connection: &'conn Connection,
        }

        let sqlite_error = |code| Error::SqliteFailure(ffi::Error::new(code), None);
        let mut versions = [0; 2];
        #[allow(
            unsafe_code,
            reason = "KSNAPSHOT D1 permits a bounded SQLite-owned header read"
        )]
        // SAFETY: HeaderConnection opens this non-Sync connection with a private cache,
        // so no other connection shares its pager. MainFile borrows it, preventing close
        // while SQLite and its VFS own the file and method table. We check the returned
        // pointers and callback, lend xRead two writable bytes for its synchronous call,
        // and neither close nor return the file pointer.
        let rc = unsafe {
            let mut file = ptr::null_mut::<ffi::sqlite3_file>();
            let rc = ffi::sqlite3_file_control(
                self.0.handle(),
                c"main".as_ptr(),
                ffi::SQLITE_FCNTL_FILE_POINTER,
                ptr::from_mut(&mut file).cast(),
            );
            if rc != ffi::SQLITE_OK {
                return Err(sqlite_error(rc));
            }
            let file = MainFile {
                file: NonNull::new(file).ok_or_else(|| sqlite_error(ffi::SQLITE_NOTFOUND))?,
                _connection: &self.0,
            };
            let read = (*file.file.as_ptr())
                .pMethods
                .as_ref()
                .and_then(|methods| methods.xRead)
                .ok_or_else(|| sqlite_error(ffi::SQLITE_NOTFOUND))?;
            read(file.file.as_ptr(), versions.as_mut_ptr().cast(), 2, 18)
        };
        if rc != ffi::SQLITE_OK {
            return Err(sqlite_error(rc));
        }
        Ok(versions)
    }
}
