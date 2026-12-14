//! Test-only instruments for idle-WAL reads: hooks at a look's barriers, and
//! `mdkg-k8-trace`, a VFS around SQLite's `unix` VFS that records, on the
//! recording thread only, every file it creates and every write, truncate,
//! delete, sync, growing `-shm` map and exclusive `-shm` lock. Registered
//! as SQLite's default once, so the strict branch's own opens (in `store`)
//! go through it too; every method passes straight through to `unix`.
#![allow(unsafe_code, reason = "test-only VFS shim")]

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use rusqlite::ffi;

/// Where a look runs a test's hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Point {
    /// The in-process inode gate is held; `open_immutable` hasn't run yet.
    BeforeOpen,
    /// The connection the lock is taken through is open; the SHARED lock
    /// isn't taken yet.
    Opened,
    /// The SHARED lock is held; nothing is read yet.
    Locked,
    /// The strict connection opened; SQLite's first SQL read hasn't run yet.
    BeforeFirstRead,
    /// A probe or a look read the store's format and side files under its
    /// SHARED lock; the connection its immutable read of a cold WAL or a
    /// rollback-mode store runs on isn't open yet.
    Inspected,
    /// A probe looked at a rollback-mode store's `-journal` (its lstat,
    /// then no RESERVED holder); the journal isn't opened yet.
    JournalLooked,
    /// A probe opened that `-journal`; nothing is checked or read on it yet.
    JournalOpened,
    /// The idle read is done; the second probe hasn't run.
    Read,
    /// The strict open and read are done; the post-read move check hasn't run.
    StrictRead,
    /// A probe's look met a writer's lock; it hasn't looked again.
    Contended,
    /// A probe's look found a half pair; it hasn't looked again.
    HalfPair,
}

/// The hooks a test set, each run once at its point.
type Hooks = Vec<(Point, Box<dyn FnOnce()>)>;

thread_local! {
    static HOOKS: RefCell<Hooks> = RefCell::new(Vec::new());
    static RECORDING: Cell<bool> = const { Cell::new(false) };
    static OPS: RefCell<Vec<Op>> = const { RefCell::new(Vec::new()) };
    static LOCKING: Cell<bool> = const { Cell::new(false) };
    static LOCKS: RefCell<Vec<c_int>> = const { RefCell::new(Vec::new()) };
}

/// Runs `f` with the lock levels this thread asks SQLite's VFS for
/// (`xLock`, on any connection) recorded, and returns them. An immutable
/// connection's pager asks for none.
pub(crate) fn locks<T>(f: impl FnOnce() -> T) -> (T, Vec<c_int>) {
    register();
    LOCKS.with(|l| l.borrow_mut().clear());
    LOCKING.with(|r| r.set(true));
    let out = f();
    LOCKING.with(|r| r.set(false));
    (out, LOCKS.with(|l| std::mem::take(&mut *l.borrow_mut())))
}

/// Runs `hook` once, the next time a look on this thread reaches `point`.
pub(crate) fn on(point: Point, hook: impl FnOnce() + 'static) {
    HOOKS.with(|h| h.borrow_mut().push((point, Box::new(hook))));
}

pub(crate) fn at(point: Point) {
    let hook = HOOKS.with(|h| {
        let mut h = h.borrow_mut();
        let i = h.iter().position(|(p, _)| *p == point)?;
        Some(h.remove(i).1)
    });
    if let Some(hook) = hook {
        hook();
    }
}

/// What the traced thread did to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
    Created(String),
    Write(c_int),
    Truncate(c_int),
    Sync(c_int),
    Delete(String),
    ShmGrow,
    ShmExclusive,
    ShmDelete,
}

/// Runs `f` with this thread's file operations recorded through the
/// tracing VFS, and returns them.
pub(crate) fn recorded<T>(f: impl FnOnce() -> T) -> (T, Vec<Op>) {
    register();
    OPS.with(|o| o.borrow_mut().clear());
    RECORDING.with(|r| r.set(true));
    let out = f();
    RECORDING.with(|r| r.set(false));
    (out, OPS.with(|o| std::mem::take(&mut *o.borrow_mut())))
}

fn record(op: Op) {
    if RECORDING.with(Cell::get) {
        OPS.with(|o| o.borrow_mut().push(op));
    }
}

#[repr(C)]
struct TraceFile {
    base: ffi::sqlite3_file,
    inner: *mut ffi::sqlite3_file,
    flags: c_int,
}

struct Vfs(*mut ffi::sqlite3_vfs);
// SAFETY: the pointers name SQLite's static `unix` VFS and a leaked copy;
// SQLite serializes its own access to them.
unsafe impl Send for Vfs {}
unsafe impl Sync for Vfs {}

static INNER: OnceLock<Vfs> = OnceLock::new();

fn inner() -> *mut ffi::sqlite3_vfs {
    INNER.get().expect("registered").0
}

fn register() {
    static REGISTERED: OnceLock<Vfs> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        // SAFETY: SQLite's `unix` VFS is static; the copy is leaked, so it
        // outlives every connection that uses it.
        unsafe {
            let unix = ffi::sqlite3_vfs_find(c"unix".as_ptr());
            assert!(!unix.is_null());
            let _ = INNER.set(Vfs(unix));
            let mut vfs = *unix;
            vfs.zName = c"mdkg-k8-trace".as_ptr();
            vfs.szOsFile = (*unix).szOsFile + std::mem::size_of::<TraceFile>() as c_int;
            vfs.pNext = std::ptr::null_mut();
            vfs.xOpen = Some(open);
            vfs.xDelete = Some(delete);
            let vfs = Box::into_raw(Box::new(vfs));
            assert_eq!(ffi::sqlite3_vfs_register(vfs, 1), ffi::SQLITE_OK);
            Vfs(vfs)
        }
    });
}

fn name(z: *const c_char) -> Option<String> {
    // SAFETY: SQLite passes a NUL-terminated name or null.
    (!z.is_null()).then(|| unsafe { CStr::from_ptr(z) }.to_string_lossy().into_owned())
}

unsafe extern "C" fn open(
    _vfs: *mut ffi::sqlite3_vfs,
    z: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    let path = name(z);
    let existed = path
        .as_deref()
        .is_none_or(|p| std::fs::symlink_metadata(p).is_ok());
    // SAFETY: SQLite allocated szOsFile bytes for `file`: our header, then
    // the inner VFS's file.
    unsafe {
        let traced = file.cast::<TraceFile>();
        let inner_file = file
            .cast::<u8>()
            .add(std::mem::size_of::<TraceFile>())
            .cast();
        (*traced).base.pMethods = std::ptr::null();
        (*traced).inner = inner_file;
        (*traced).flags = flags;
        let vfs = inner();
        let rc = (*vfs).xOpen.expect("xOpen")(vfs, z, inner_file, flags, out);
        if rc == ffi::SQLITE_OK && !(*inner_file).pMethods.is_null() {
            (*traced).base.pMethods = &METHODS;
            if !existed && let Some(path) = path {
                record(Op::Created(path));
            }
        }
        rc
    }
}

unsafe extern "C" fn delete(_vfs: *mut ffi::sqlite3_vfs, z: *const c_char, sync: c_int) -> c_int {
    if let Some(path) = name(z) {
        record(Op::Delete(path));
    }
    // SAFETY: passed straight through to the inner VFS.
    unsafe {
        let vfs = inner();
        (*vfs).xDelete.expect("xDelete")(vfs, z, sync)
    }
}

/// The inner file and its methods.
unsafe fn parts(
    f: *mut ffi::sqlite3_file,
) -> (
    *mut ffi::sqlite3_file,
    &'static ffi::sqlite3_io_methods,
    c_int,
) {
    // SAFETY: every file with these methods is a TraceFile whose inner file
    // opened (its methods are set).
    unsafe {
        let t = f.cast::<TraceFile>();
        ((*t).inner, &*(*(*t).inner).pMethods, (*t).flags)
    }
}

macro_rules! pass {
    ($f:expr, $method:ident $(, $arg:expr)*) => {{
        // SAFETY: passed straight through to the inner file's method.
        unsafe {
            let (inner, m, _) = parts($f);
            match m.$method {
                Some(method) => method(inner $(, $arg)*),
                None => ffi::SQLITE_IOERR,
            }
        }
    }};
}

unsafe extern "C" fn close(f: *mut ffi::sqlite3_file) -> c_int {
    pass!(f, xClose)
}
unsafe extern "C" fn read(
    f: *mut ffi::sqlite3_file,
    b: *mut c_void,
    n: c_int,
    o: ffi::sqlite3_int64,
) -> c_int {
    pass!(f, xRead, b, n, o)
}
unsafe extern "C" fn write(
    f: *mut ffi::sqlite3_file,
    b: *const c_void,
    n: c_int,
    o: ffi::sqlite3_int64,
) -> c_int {
    // SAFETY: f is a TraceFile.
    record(Op::Write(unsafe { parts(f) }.2));
    pass!(f, xWrite, b, n, o)
}
unsafe extern "C" fn truncate(f: *mut ffi::sqlite3_file, size: ffi::sqlite3_int64) -> c_int {
    // SAFETY: f is a TraceFile.
    record(Op::Truncate(unsafe { parts(f) }.2));
    pass!(f, xTruncate, size)
}
unsafe extern "C" fn sync(f: *mut ffi::sqlite3_file, flags: c_int) -> c_int {
    // SAFETY: f is a TraceFile.
    record(Op::Sync(unsafe { parts(f) }.2));
    pass!(f, xSync, flags)
}
unsafe extern "C" fn file_size(f: *mut ffi::sqlite3_file, size: *mut ffi::sqlite3_int64) -> c_int {
    pass!(f, xFileSize, size)
}
unsafe extern "C" fn lock(f: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    if LOCKING.with(Cell::get) {
        LOCKS.with(|l| l.borrow_mut().push(level));
    }
    pass!(f, xLock, level)
}
unsafe extern "C" fn unlock(f: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    pass!(f, xUnlock, level)
}
unsafe extern "C" fn check_reserved(f: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    pass!(f, xCheckReservedLock, out)
}
unsafe extern "C" fn file_control(f: *mut ffi::sqlite3_file, op: c_int, arg: *mut c_void) -> c_int {
    pass!(f, xFileControl, op, arg)
}
unsafe extern "C" fn sector_size(f: *mut ffi::sqlite3_file) -> c_int {
    pass!(f, xSectorSize)
}
unsafe extern "C" fn device(f: *mut ffi::sqlite3_file) -> c_int {
    pass!(f, xDeviceCharacteristics)
}
unsafe extern "C" fn shm_map(
    f: *mut ffi::sqlite3_file,
    page: c_int,
    size: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    if extend != 0 {
        record(Op::ShmGrow);
    }
    pass!(f, xShmMap, page, size, extend, out)
}
unsafe extern "C" fn shm_lock(
    f: *mut ffi::sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    if flags & ffi::SQLITE_SHM_EXCLUSIVE != 0 && flags & ffi::SQLITE_SHM_LOCK != 0 {
        record(Op::ShmExclusive);
    }
    pass!(f, xShmLock, offset, n, flags)
}
unsafe extern "C" fn shm_barrier(f: *mut ffi::sqlite3_file) {
    // SAFETY: passed straight through to the inner file's method.
    unsafe {
        let (inner, m, _) = parts(f);
        if let Some(barrier) = m.xShmBarrier {
            barrier(inner);
        }
    }
}
unsafe extern "C" fn shm_unmap(f: *mut ffi::sqlite3_file, delete: c_int) -> c_int {
    if delete != 0 {
        record(Op::ShmDelete);
    }
    pass!(f, xShmUnmap, delete)
}
unsafe extern "C" fn fetch(
    f: *mut ffi::sqlite3_file,
    o: ffi::sqlite3_int64,
    n: c_int,
    out: *mut *mut c_void,
) -> c_int {
    pass!(f, xFetch, o, n, out)
}
unsafe extern "C" fn unfetch(
    f: *mut ffi::sqlite3_file,
    o: ffi::sqlite3_int64,
    p: *mut c_void,
) -> c_int {
    pass!(f, xUnfetch, o, p)
}

static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 3,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(write),
    xTruncate: Some(truncate),
    xSync: Some(sync),
    xFileSize: Some(file_size),
    xLock: Some(lock),
    xUnlock: Some(unlock),
    xCheckReservedLock: Some(check_reserved),
    xFileControl: Some(file_control),
    xSectorSize: Some(sector_size),
    xDeviceCharacteristics: Some(device),
    xShmMap: Some(shm_map),
    xShmLock: Some(shm_lock),
    xShmBarrier: Some(shm_barrier),
    xShmUnmap: Some(shm_unmap),
    xFetch: Some(fetch),
    xUnfetch: Some(unfetch),
};
