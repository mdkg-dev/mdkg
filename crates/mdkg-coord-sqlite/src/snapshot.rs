//! On-demand, standalone coordinator images. The source always uses the
//! canonical SQLite name and never goes through coordinator open/upgrade.

use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use rustix::fs::{CWD, RenameFlags, renameat_with};

use crate::store::{
    self, RECOVERY_SIDES, StoreError, check_mail_schema, copy_all, load, may_write, meta,
    side_path, sync,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Host,
    Source,
    Busy,
    Recovery,
    Changed,
    Filesystem,
    Destination,
    InvalidImage,
    UnsupportedImage,
    Length,
    Integrity,
    Chain,
    State,
    Deadline,
    Durability,
    WritesForbidden,
    Io,
}

#[derive(Debug)]
pub struct SnapshotError {
    pub kind: Refusal,
    detail: String,
}

impl SnapshotError {
    fn new(kind: Refusal, detail: impl std::fmt::Display) -> Self {
        Self {
            kind,
            detail: detail.to_string(),
        }
    }
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for SnapshotError {}

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        Self::new(Refusal::Io, error)
    }
}

impl From<rusqlite::Error> for SnapshotError {
    fn from(error: rusqlite::Error) -> Self {
        let kind = match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Refusal::Busy,
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => Refusal::Integrity,
            _ => Refusal::Io,
        };
        Self::new(kind, error)
    }
}

impl From<StoreError> for SnapshotError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Sqlite(error) => error.into(),
            StoreError::WritesForbidden => Self::new(Refusal::WritesForbidden, error),
            other => Self::new(Refusal::Io, other),
        }
    }
}

type Result<T> = std::result::Result<T, SnapshotError>;
type Identity = (u64, u64);
type FileGates = Mutex<HashMap<Identity, Weak<RwLock<()>>>>;

fn identity(metadata: &Metadata) -> Identity {
    (metadata.dev(), metadata.ino())
}

// POSIX releases every process-owned lock on an inode when any descriptor
// on it closes. Exclude raw recovery reads and strict read probes while
// capture holds the inode, including when its side files are transient.
fn file_gate(metadata: &Metadata) -> Arc<RwLock<()>> {
    static GATES: OnceLock<FileGates> = OnceLock::new();
    let mut gates = GATES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    gates.retain(|_, gate| gate.strong_count() != 0);
    let entry = gates.entry(identity(metadata)).or_default();
    if let Some(gate) = entry.upgrade() {
        return gate;
    }
    let gate = Arc::new(RwLock::new(()));
    *entry = Arc::downgrade(&gate);
    gate
}

pub(crate) fn with_source_gate<T>(path: &Path, read: impl FnOnce() -> T) -> io::Result<T> {
    let metadata = fs::metadata(path)?;
    // This thread holds the gate exclusively for this file: the
    // probe runs inside that hold, and taking the gate again would refuse.
    // If `path` moved to another inode while this thread holds the gate on
    // the old one, fail instead of probing an unlocked replacement.
    if let Some(held) = HELD.with(std::cell::Cell::get) {
        if held == identity(&metadata) {
            return Ok(read());
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "coordinator file moved under the held gate",
        ));
    }
    let gate = file_gate(&metadata);
    let _probe = gate.try_read().map_err(|_| busy_gate())?;
    Ok(read())
}

fn busy_gate() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "a coordinator snapshot holds the file",
    )
}

thread_local! {
    /// The file whose gate this thread holds exclusively
    /// ([`with_source_gate_held`]).
    static HELD: std::cell::Cell<Option<Identity>> = const { std::cell::Cell::new(None) };
}

/// Runs `look` holding the gate of the file at `path` exclusively, marked
/// as held on this thread, so a strict open inside it runs its probe under
/// this hold instead of refusing itself. Passes the locked file's
/// `(dev, ino)` so the look can verify its opened handle matches the gated
/// inode. Excludes captures and every other probe of the file in
/// this process, whose raw descriptor's close would drop the look's POSIX
/// lock. `WouldBlock` while one holds it.
pub(crate) fn with_source_gate_held<T>(
    path: &Path,
    look: impl FnOnce(Identity) -> T,
) -> io::Result<T> {
    struct Mark(Option<Identity>);
    impl Drop for Mark {
        fn drop(&mut self) {
            HELD.with(|held| held.set(self.0));
        }
    }
    let metadata = fs::metadata(path)?;
    let id = identity(&metadata);
    let gate = file_gate(&metadata);
    let _held = gate.try_write().map_err(|_| busy_gate())?;
    let _mark = Mark(HELD.with(|held| held.replace(Some(id))));
    Ok(look(id))
}

/// Blocking counterpart to [`with_source_gate_held`] for concurrent
/// non-writing cold-store probes: serializes threads on the in-process
/// `RwLock` without polling or sleeping, while failing fast on same-thread
/// re-entry so it cannot self-deadlock. With a `deadline`, it polls for the
/// gate until then and fails with [`io::ErrorKind::TimedOut`] ([`gate_timed_out`]).
pub(crate) fn with_source_gate_blocking<T>(
    path: &Path,
    deadline: Option<std::time::Instant>,
    look: impl FnOnce(Identity) -> T,
) -> io::Result<T> {
    struct Mark(Option<Identity>);
    impl Drop for Mark {
        fn drop(&mut self) {
            HELD.with(|held| held.set(self.0));
        }
    }
    let metadata = fs::metadata(path)?;
    let id = identity(&metadata);
    let prev = HELD.with(|held| held.get());
    if prev == Some(id) {
        return Err(busy_gate());
    }
    let gate = file_gate(&metadata);
    // Avoid A -> B -> A / lock-order deadlocks when a callback nests a second
    // probe on another store by using a nonblocking acquisition whenever this
    // thread already holds any source gate.
    let _held = if prev.is_some() {
        gate.try_write().map_err(|_| busy_gate())?
    } else if let Some(deadline) = deadline {
        // Polls through the crate's uncounted waiter, at a millisecond:
        // another thread holds the gate for one look only.
        let tick = std::time::Duration::from_millis(1);
        let waited = crate::wake::Waiter::polling("source_gate_busy")
            .uncounted()
            .with_poll_bounds(tick, tick)
            .wait_for_rung(deadline, None, &mut |_| {}, || {
                Ok::<_, std::convert::Infallible>(match gate.try_write() {
                    Ok(held) => Some(held),
                    Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
                    Err(std::sync::TryLockError::WouldBlock) => None,
                })
            });
        match waited {
            Ok(crate::wake::Waited::Found(held)) => held,
            Ok(
                crate::wake::Waited::Deadline
                | crate::wake::Waited::Stopped
                | crate::wake::Waited::Stale,
            ) => return Err(io::Error::new(io::ErrorKind::TimedOut, GateDeadline)),
            Err(never) => match never {},
        }
    } else {
        gate.write().unwrap_or_else(|e| e.into_inner())
    };
    let _mark = Mark(HELD.with(|held| held.replace(Some(id))));
    Ok(look(id))
}

/// [`with_source_gate_blocking`]'s deadline passing while another look held
/// the gate: a `TimedOut` told apart from the filesystem's own
/// ([`gate_timed_out`]).
#[derive(Debug)]
struct GateDeadline;

impl std::fmt::Display for GateDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another look held the coordinator store's gate past the read's deadline")
    }
}

impl std::error::Error for GateDeadline {}

/// Whether `e` is [`with_source_gate_blocking`]'s deadline, not an I/O
/// error of its own.
pub(crate) fn gate_timed_out(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<GateDeadline>())
}

#[cfg(test)]
thread_local! {
    /// Test-only: [`known_local_fs`] calls every filesystem not known-local
    /// on this thread, as a network one reads.
    pub(crate) static NOT_LOCAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the store at `path` (or its nearest existing ancestor when
/// absent) is on a known-local filesystem, whose POSIX locks SQLite's
/// locking relies on (as capture checks its source). Preserves non-ENOENT
/// path errors instead of hiding them behind an unsupported-filesystem
/// refusal.
pub(crate) fn known_local_fs(path: &Path) -> io::Result<bool> {
    #[cfg(test)]
    if NOT_LOCAL.with(std::cell::Cell::get) {
        return Ok(false);
    }
    match rustix::fs::statfs(path) {
        Ok(stat) => return Ok(local_filesystem(&stat)),
        Err(rustix::io::Errno::NOENT) => {}
        Err(err) => return Err(io::Error::from(err)),
    }
    for ancestor in path.ancestors().skip(1) {
        let dir = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        match rustix::fs::statfs(dir) {
            Ok(stat) => return Ok(local_filesystem(&stat)),
            Err(rustix::io::Errno::NOENT) => continue,
            Err(err) => return Err(io::Error::from(err)),
        }
    }
    Ok(false)
}

pub(crate) fn read_header(path: &Path, bytes: &mut [u8]) -> io::Result<()> {
    // A raw descriptor's close drops every POSIX lock on the file: never
    // inside a look that holds one ([`with_source_gate_held`]).
    if HELD.with(std::cell::Cell::get).is_some() {
        return Err(busy_gate());
    }
    with_source_gate(path, || File::open(path)?.read_exact(bytes))?
}

pub(crate) fn file_uri(path: &Path, parameters: &str) -> String {
    use std::fmt::Write as _;
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a string");
        }
    }
    uri.push('?');
    uri.push_str(parameters);
    uri
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotHead {
    pub store: String,
    pub seq: u64,
    pub hash: String,
}

#[derive(Debug)]
pub struct Captured {
    pub path: PathBuf,
    pub head: SnapshotHead,
    pub weak_sync: bool,
}

const SOURCE_BUDGET: Duration = Duration::from_secs(4);
const COPY_PAGES: i32 = 128;
const PREFIX: &str = ".mdkg-snapshot-";
const SNAPSHOT_APPLICATION_ID: i32 = i32::from_be_bytes(*b"MDKS");
static SINGLE_OP_CLI: AtomicBool = AtomicBool::new(false);

/// Called by the CLI binary only when capture is the process's sole operation.
/// SQLite's read-only SHM mapping can otherwise prevent local writers from opening.
pub fn allow_single_op_cli_capture() {
    SINGLE_OP_CLI.store(true, Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    OpeningActive,
    Pinned,
    CopiedPages(StepResult),
    SourceClosed,
    Staging,
    Published,
}

/// Admission to snapshot capture in the single-operation CLI.
#[derive(Debug)]
pub struct CliCapture(());

impl CliCapture {
    pub fn for_host() -> Result<Self> {
        if SINGLE_OP_CLI.load(Ordering::Relaxed) {
            return Ok(Self(()));
        }
        let bin = mdkg_format::program::BIN;
        Err(SnapshotError::new(
            Refusal::Host,
            format!(
                "Capture requires a single-operation CLI process. Run `{bin} store snapshot <destination>`."
            ),
        ))
    }

    pub fn capture(self, source: &Path, destination: &Path) -> Result<Captured> {
        capture_with(source, destination, SOURCE_BUDGET, |_| {})
    }
}

fn capture_with(
    source: &Path,
    destination: &Path,
    budget: Duration,
    mut progress: impl FnMut(Phase),
) -> Result<Captured> {
    may_write()?;
    let source =
        checked_directory(parent(source)?, Refusal::Source)?.join(source.file_name().ok_or_else(
            || SnapshotError::new(Refusal::Source, "source must name a coordinator file"),
        )?);
    let source_dir = parent(&source)?;
    let source_meta =
        fs::symlink_metadata(&source).map_err(|e| SnapshotError::new(Refusal::Source, e))?;
    if !source_meta.is_file() || source_meta.len() == 0 || source_meta.nlink() != 1 {
        return Err(SnapshotError::new(
            Refusal::Source,
            "source must be a nonempty regular database with one link",
        ));
    }
    check_filesystem(source_dir, &source_meta)?;
    let destination_dir = checked_directory(parent(destination)?, Refusal::Destination)?;
    let name = snapshot_name(destination, Refusal::Destination)?;
    if destination_dir.starts_with(source_dir) {
        return Err(SnapshotError::new(
            Refusal::Destination,
            "destination must be outside the live store directory",
        ));
    }
    let destination = destination_dir.join(name);
    check_destination(&destination)?;
    let stage = Stage::new(&destination_dir)?;
    let mut scratch = Connection::open("")?;
    scratch.pragma_update(None, "synchronous", "OFF")?;
    let head = copy_source(&source, &source_meta, &mut scratch, budget, &mut progress)?;
    progress(Phase::SourceClosed);
    let image = stage.image();
    write_image(&scratch, &image)?;
    progress(Phase::Staging);
    drop(scratch);
    if verify(&image)? != head {
        return Err(SnapshotError::new(
            Refusal::Changed,
            "staged head differs from the captured head",
        ));
    }
    let mut weak_sync = durability(
        &destination,
        File::open(&image).and_then(|file| sync(&file, "snapshot_file_sync")),
    )?;
    weak_sync |= sync_directory(&stage.0, &destination, "snapshot_stage_sync")?;
    check_destination(&destination)?;
    renameat_with(CWD, &image, CWD, &destination, RenameFlags::NOREPLACE).map_err(|error| {
        let kind = if error == rustix::io::Errno::EXIST {
            Refusal::Destination
        } else {
            Refusal::Io
        };
        SnapshotError::new(kind, format!("publish {}: {error}", destination.display()))
    })?;
    progress(Phase::Published);
    weak_sync |= sync_directory(&destination_dir, &destination, "snapshot_publish_sync")?;
    Ok(Captured {
        path: destination,
        head,
        weak_sync,
    })
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .map(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        })
        .ok_or_else(|| SnapshotError::new(Refusal::Io, "path has no parent directory"))
}

fn checked_directory(path: &Path, kind: Refusal) -> Result<PathBuf> {
    let absolute = std::path::absolute(path).map_err(|e| SnapshotError::new(kind, e))?;
    let ancestors: Vec<_> = absolute.ancestors().collect();
    for directory in ancestors.into_iter().rev() {
        let meta = fs::symlink_metadata(directory).map_err(|e| SnapshotError::new(kind, e))?;
        if !meta.is_dir() {
            return Err(SnapshotError::new(
                kind,
                format!(
                    "{} must be a directory without symlinks",
                    directory.display()
                ),
            ));
        }
    }
    absolute
        .canonicalize()
        .map_err(|e| SnapshotError::new(kind, e))
}

fn snapshot_name(path: &Path, kind: Refusal) -> Result<&std::ffi::OsStr> {
    let name = path
        .file_name()
        .ok_or_else(|| SnapshotError::new(kind, "snapshot path must name a file"))?;
    let bytes = name.as_bytes();
    if RECOVERY_SIDES.iter().any(|suffix| {
        bytes.len() >= suffix.len()
            && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    }) {
        return Err(SnapshotError::new(
            kind,
            "a SQLite sidecar name cannot be a snapshot",
        ));
    }
    Ok(name)
}

fn check_filesystem(directory: &Path, source: &Metadata) -> Result<()> {
    store::injected_io("snapshot_filesystem")
        .map_err(|e| SnapshotError::new(Refusal::Filesystem, e))?;
    let stat =
        rustix::fs::statfs(directory).map_err(|e| SnapshotError::new(Refusal::Filesystem, e))?;
    if fs::metadata(directory)?.dev() == source.dev() && local_filesystem(&stat) {
        return Ok(());
    }
    Err(SnapshotError::new(
        Refusal::Filesystem,
        "source needs a supported local filesystem with SQLite POSIX locking",
    ))
}

#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
fn local_filesystem(stat: &rustix::fs::StatFs) -> bool {
    let name: Vec<_> = stat
        .f_fstypename
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    matches!(
        name.as_slice(),
        b"apfs" | b"hfs" | b"ufs" | b"zfs" | b"tmpfs"
    )
}

#[cfg(target_os = "linux")]
fn local_filesystem(stat: &rustix::fs::StatFs) -> bool {
    // Same known-local families as the graph's lock check.
    matches!(
        stat.f_type as u32,
        0xef53
            | 0x5846_5342
            | 0x9123_683e
            | 0x0102_1994
            | 0x2fc1_2fc1
            | 0xf2f5_2010
            | 0x794c_7630
            | 0x5265_4973
            | 0x3153_464a
            | 0xca45_1a4e
            | 0x7366_746e
            | 0x0000_482b
    )
}

fn entry(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_adjacent(path: &Path, suffixes: &[&str], kind: Refusal) -> Result<()> {
    for suffix in suffixes {
        let adjacent = side_path(path, suffix);
        if entry(&adjacent)?.is_some() {
            return Err(SnapshotError::new(
                kind,
                format!("{} exists", adjacent.display()),
            ));
        }
    }
    Ok(())
}

fn check_destination(path: &Path) -> Result<()> {
    check_adjacent(
        path,
        &["", "-journal", "-wal", "-shm"],
        Refusal::Destination,
    )
}

fn source_sidecars(path: &Path) -> io::Result<[Option<Identity>; 2]> {
    let side = |suffix| entry(&side_path(path, suffix)).map(|m| m.as_ref().map(identity));
    Ok([side("-wal")?, side("-shm")?])
}

fn copy_source(
    path: &Path,
    metadata: &Metadata,
    scratch: &mut Connection,
    budget: Duration,
    progress: &mut impl FnMut(Phase),
) -> Result<SnapshotHead> {
    let gate = file_gate(metadata);
    let _capture = gate.try_write().map_err(|_| {
        SnapshotError::new(
            Refusal::Busy,
            "another coordinator snapshot or header probe is running",
        )
    })?;
    check_adjacent(path, &["-journal"], Refusal::Recovery)?;
    let sides = source_sidecars(path)?;
    if sides[0].is_some() != sides[1].is_some() {
        return Err(SnapshotError::new(
            Refusal::Recovery,
            "coordinator has an incomplete WAL/SHM pair; retry after a writer opens it",
        ));
    }
    if sides.iter().all(Option::is_some) {
        progress(Phase::OpeningActive);
        if let Some(head) = copy_active(path, metadata, scratch, progress)? {
            return Ok(head);
        }
    }
    copy_exclusive(path, metadata, scratch, budget, progress)
}

fn open_source(path: impl AsRef<Path>) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // SQLite can silently fall back to a read-only main descriptor. Refuse
    // before the first read, which could make an empty WAL that needs that
    // writable descriptor for the exclusive fallback to clean it up.
    if connection.is_readonly("main")? {
        return Err(SnapshotError::new(
            Refusal::Source,
            "capture needs a writable coordinator file to clean up transient sidecars",
        ));
    }
    connection.busy_timeout(Duration::ZERO)?;
    Ok(connection)
}

fn copy_active(
    path: &Path,
    metadata: &Metadata,
    scratch: &mut Connection,
    progress: &mut impl FnMut(Phase),
) -> Result<Option<SnapshotHead>> {
    // This opener can reuse SHM but never create it. Preserve inherited
    // sidecars even if the very first read or schema check refuses.
    let source = open_source(file_uri(path, "mode=rw&readonly_shm=1"))?;
    source.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    let result = (|| {
        let tx = source.unchecked_transaction()?;
        if journal_mode(&tx)? != "wal" {
            return Err(SnapshotError::new(
                Refusal::Changed,
                "source left WAL mode before it was pinned",
            ));
        }
        let head = pinned_head(&tx, path, metadata)?;
        progress(Phase::Pinned);
        copy_all(&tx, scratch)?;
        check_source(path, metadata)?;
        tx.finish()?;
        Ok(Some(head))
    })();
    if result.is_err()
        && entry(&side_path(path, "-shm"))?.is_none()
        && entry(&side_path(path, "-wal"))?.is_none_or(|wal| wal.is_file() && wal.len() == 0)
    {
        // The last closer won the race. Close this reader before acquiring
        // the exclusive path, which also cleans up any empty WAL SQLite
        // opened before discovering the missing SHM.
        return Ok(None);
    }
    result
}

fn copy_exclusive(
    path: &Path,
    metadata: &Metadata,
    scratch: &mut Connection,
    budget: Duration,
    progress: &mut impl FnMut(Phase),
) -> Result<SnapshotHead> {
    let started = Instant::now();
    let source = open_source(path)?;
    // Keep close-time cleanup enabled. Both the success and every error
    // close this connection before returning to the capture caller.
    source.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")?;
    let tx = source.unchecked_transaction()?;
    let _mode = journal_mode(&tx)?;
    let head = pinned_head(&tx, path, metadata)?;
    progress(Phase::Pinned);
    let copy = Backup::new(&tx, scratch)?;
    loop {
        check_budget(started, budget)?;
        let step = copy.step(COPY_PAGES)?;
        progress(Phase::CopiedPages(step));
        check_budget(started, budget)?;
        match step {
            StepResult::Done => break,
            StepResult::More => {}
            _ => {
                return Err(SnapshotError::new(
                    Refusal::Busy,
                    "exclusive backup could not advance",
                ));
            }
        }
    }
    drop(copy);
    check_source(path, metadata)?;
    tx.finish()?;
    Ok(head)
}

fn check_budget(started: Instant, budget: Duration) -> Result<()> {
    if started.elapsed() >= budget {
        return Err(SnapshotError::new(
            Refusal::Deadline,
            "exclusive snapshot exceeded its copy budget",
        ));
    }
    Ok(())
}

fn journal_mode(connection: &Connection) -> rusqlite::Result<String> {
    connection.pragma_query_value(None, "journal_mode", |row| row.get(0))
}

fn check_source(path: &Path, metadata: &Metadata) -> Result<()> {
    if entry(path)?.is_none_or(|found| identity(&found) != identity(metadata)) {
        return Err(SnapshotError::new(
            Refusal::Changed,
            "coordinator file changed during capture",
        ));
    }
    check_adjacent(path, &["-journal"], Refusal::Recovery)
}

fn pinned_head(connection: &Connection, path: &Path, metadata: &Metadata) -> Result<SnapshotHead> {
    check_source(path, metadata)?;
    check_mail_schema(connection).map_err(schema_refusal)?;
    let store = meta(connection, "store_id")?
        .ok_or_else(|| SnapshotError::new(Refusal::Chain, "missing store ID"))?;
    let (seq, hash) = crate::log::noted_head(connection)
        .map_err(|e| SnapshotError::new(Refusal::Chain, e))?
        .ok_or_else(|| SnapshotError::new(Refusal::Chain, "missing recorded log head"))?;
    Ok(SnapshotHead { store, seq, hash })
}

fn write_image(scratch: &Connection, image: &Path) -> Result<()> {
    drop(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(image)?,
    );
    let mut connection = open_source(image)?;
    copy_all(scratch, &mut connection)?;
    let mode: String = connection.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
    if mode != "delete" {
        return Err(SnapshotError::new(
            Refusal::UnsupportedImage,
            "snapshot did not enter DELETE journal mode",
        ));
    }
    connection.pragma_update(None, "application_id", SNAPSHOT_APPLICATION_ID)?;
    connection.close().map_err(|(_, error)| error)?;
    Ok(())
}

fn durability<T>(path: &Path, result: io::Result<T>) -> Result<T> {
    result.map_err(|error| {
        SnapshotError::new(
            Refusal::Durability,
            format!("sync for {} failed: {error}", path.display()),
        )
    })
}

fn sync_directory(dir: &Path, destination: &Path, step: &'static str) -> Result<bool> {
    durability(
        destination,
        File::open(dir).and_then(|file| sync(&file, step)),
    )
}

struct Stage(PathBuf);

impl Stage {
    fn new(destination_dir: &Path) -> io::Result<Self> {
        if rustix::fs::statfs(destination_dir).is_ok_and(|stat| local_filesystem(&stat)) {
            store::scan_recovery_dir(destination_dir, Self::remove_if_stale);
        }
        let path = destination_dir.join(format!(
            "{PREFIX}{}-{}",
            std::process::id(),
            mdkg_format::Uuid7::now()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    fn remove_if_stale(entry: fs::DirEntry) {
        let name = entry.file_name();
        let path = entry.path();
        if let Some((pid, id)) = name
            .to_str()
            .and_then(|s| s.strip_prefix(PREFIX))
            .and_then(|s| s.split_once('-'))
            && mdkg_format::Uuid7::parse(id).is_ok()
            && let Ok(metadata) = path.symlink_metadata()
            && metadata.is_dir()
            && metadata.mode() & 0o777 == 0o700
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata
                .modified()
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > store::STALE_RECOVERY_COPY)
            && pid.parse().is_ok_and(mdkg_session::host::pid_absent)
        {
            Self::remove(&path);
        }
    }

    fn image(&self) -> PathBuf {
        self.0.join("image.sqlite")
    }

    fn remove(path: &Path) {
        let image = path.join("image.sqlite");
        for suffix in RECOVERY_SIDES {
            let _ = fs::remove_file(side_path(&image, suffix));
        }
        let _ = fs::remove_file(image);
        let _ = fs::remove_dir(path);
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        Self::remove(&self.0);
    }
}

pub fn verify(path: &Path) -> Result<SnapshotHead> {
    let name = snapshot_name(path, Refusal::InvalidImage)?;
    // SQLite's NOFOLLOW rejects a symlink in any component. Resolve the
    // containing directory, then still refuse a symlink at the file itself.
    let canonical = parent(path)?.canonicalize()?.join(name);
    let path = canonical.as_path();
    let before = entry(path)?
        .filter(|m| m.is_file() && m.nlink() == 1)
        .ok_or_else(|| {
            SnapshotError::new(
                Refusal::InvalidImage,
                "snapshot must be an existing single-link regular file",
            )
        })?;
    check_adjacent(path, &RECOVERY_SIDES, Refusal::UnsupportedImage)?;
    if before.len() < 100 {
        return Err(SnapshotError::new(
            Refusal::Length,
            "snapshot is shorter than its SQLite header",
        ));
    }
    // SQLite manages the main-file descriptor with its other connections.
    // A raw open and close here could release their POSIX locks.
    let connection = crate::sqlite_header::HeaderConnection::open_immutable(path)?;
    connection
        .connection()
        .pragma_update(None, "temp_store", "MEMORY")?;
    let tx = connection.connection().unchecked_transaction()?;
    let page_size: u32 = tx.pragma_query_value(None, "page_size", |row| row.get(0))?;
    let page_count: u32 = tx.pragma_query_value(None, "page_count", |row| row.get(0))?;
    if u64::from(page_size).checked_mul(u64::from(page_count)) != Some(before.len()) {
        return Err(SnapshotError::new(
            Refusal::Length,
            "snapshot length differs from SQLite's page count",
        ));
    }
    let application_id: i32 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if application_id != SNAPSHOT_APPLICATION_ID {
        return Err(SnapshotError::new(
            Refusal::UnsupportedImage,
            "file was not stamped as a standalone coordinator snapshot",
        ));
    }
    // An immutable pager ignores WAL. Check both physical header bytes.
    if connection.read_format_versions()? != [1, 1] {
        return Err(SnapshotError::new(
            Refusal::UnsupportedImage,
            "snapshot header must specify standalone rollback mode",
        ));
    }
    let check: String = tx.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if check != "ok" {
        return Err(SnapshotError::new(Refusal::Integrity, check));
    }
    check_mail_schema(&tx).map_err(schema_refusal)?;
    store::check_coordinator_structure(&tx, store::SCHEMA_VERSION).map_err(schema_refusal)?;
    let (log, _) = read_log(&tx)
        .and_then(LogInput::verify)
        .map_err(|e| SnapshotError::new(Refusal::Chain, e))?;
    load(&tx, 0).map_err(|e| SnapshotError::new(Refusal::State, e))?;
    tx.finish()?;
    connection.close()?;
    check_adjacent(path, &RECOVERY_SIDES, Refusal::Changed)?;
    if entry(path)?.is_none_or(|after| !same_image(&before, &after)) {
        return Err(SnapshotError::new(
            Refusal::Changed,
            "snapshot changed during verification",
        ));
    }
    Ok(SnapshotHead {
        store: log.store,
        seq: log.count,
        hash: log.head,
    })
}

fn same_image(before: &Metadata, after: &Metadata) -> bool {
    identity(before) == identity(after)
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

fn schema_refusal(error: StoreError) -> SnapshotError {
    SnapshotError::new(Refusal::UnsupportedImage, error)
}

pub(crate) struct LogInput {
    rows: Vec<(u64, String, String)>,
    journal: Vec<(i64, serde_json::Value, serde_json::Value)>,
    store: String,
    noted: Option<(u64, String)>,
}

pub(crate) fn read_log(connection: &Connection) -> std::result::Result<LogInput, StoreError> {
    store::check_schema(connection)?;
    Ok(LogInput {
        rows: crate::log::texts(connection)?,
        journal: store::journal_rows(connection)?,
        store: meta(connection, "store_id")?.unwrap_or_default(),
        noted: crate::log::noted_head(connection)?,
    })
}

impl LogInput {
    pub(crate) fn verify(self) -> std::result::Result<(crate::LogReport, Vec<String>), StoreError> {
        let Self {
            rows,
            journal,
            store,
            noted,
        } = self;
        let bad = |why: String| StoreError::Log(why);
        let mut chain = Vec::with_capacity(rows.len());
        let mut texts = Vec::with_capacity(rows.len());
        for (seq, hash, text) in rows {
            let (record, computed) = mdkg_log::record::Record::parse(&text)
                .map_err(|e| bad(format!("seq {seq}: {e}")))?;
            if record.seq != seq || computed != hash {
                return Err(bad(format!(
                    "seq {seq}: the row's seq or hash doesn't match its record"
                )));
            }
            chain.push((record, computed));
            texts.push(text);
        }
        mdkg_log::bundle::check_chain(&store, &chain).map_err(|e| bad(e.to_string()))?;
        let (last, head) = chain
            .last()
            .map(|(r, h)| (r.seq, h.clone()))
            .unwrap_or_default();
        if noted.as_ref() != Some(&(last, head.clone())) {
            return Err(bad(format!(
                "the chain ends at seq {last}, but the store last wrote {}: records were \
                 dropped from its end",
                noted.map_or_else(|| "no head".to_string(), |(s, h)| format!("seq {s} ({h})"))
            )));
        }
        let journal_from = chain[0]
            .0
            .body
            .get("journal_seq")
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| bad("the genesis has no journal_seq".into()))?;
        // Entries after the genesis, each matched by exactly one record of
        // a coordinator kind. Imported records (the `count` after a
        // `log.import`) and other kinds' bodies stay opaque.
        let mut entries = journal.iter().filter(|(seq, ..)| *seq > journal_from);
        let mut imported = 0u64;
        for (record, _) in &chain {
            if imported > 0 {
                imported -= 1;
                continue;
            }
            if record.kind == "log.import" {
                imported = record
                    .body
                    .get("count")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                continue;
            }
            if !crate::log::COORDINATOR_KINDS.contains(&record.kind.as_str()) {
                continue;
            }
            let Some(j) = record.body.get("journal") else {
                return Err(bad(format!(
                    "seq {}: a {} record without its journal entry",
                    record.seq, record.kind
                )));
            };
            let Some((seq, command, outcome)) = entries.next() else {
                return Err(bad(format!(
                    "seq {}: records journal entry {j}, which the journal doesn't have",
                    record.seq
                )));
            };
            if j.as_i64() != Some(*seq)
                || record.body.get("command") != Some(command)
                || record.body.get("outcome") != Some(outcome)
            {
                return Err(bad(format!(
                    "seq {}: records journal entry {j}, but the journal's entry {seq} differs",
                    record.seq
                )));
            }
        }
        if let Some((seq, ..)) = entries.next() {
            return Err(bad(format!("journal entry {seq} has no record")));
        }
        Ok((
            crate::LogReport {
                store,
                count: last,
                head,
                journal_from,
            },
            texts,
        ))
    }
}

#[cfg(test)]
mod tests;
