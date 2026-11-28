//! File locks for machine test admission and first-launch serialization.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek as _, Write as _};
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod profile;
pub use profile::{
    MachineProfile, ProfileValue, first_launch_dir, machine_profile_path, machine_test_lock,
    read_machine_profile,
};

const HOLDER_HEADER: &str = "mdkg-machine-test-lock-v1\n";

/// The most slots one machine test lock may name (`test_lock_slots`).
pub const MAX_TEST_LOCK_SLOTS: u32 = 64;

/// Settings resolved from the trusted machine profile and environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockSpec {
    /// Slot 0's file; slot i>0 is its sibling named with `.slot<i>` added.
    pub path: PathBuf,
    pub wait: Duration,
    /// How many slot files the lock names, 1 to [`MAX_TEST_LOCK_SLOTS`].
    pub slots: u32,
    pub required: bool,
    pub configured_path: bool,
    pub configured_wait: bool,
    pub configured_slots: bool,
}

impl LockSpec {
    /// Every slot's file, slot 0 first.
    pub fn slot_paths(&self) -> io::Result<Vec<PathBuf>> {
        slot_paths(&self.path, self.slots)
    }

    /// Inspect every slot without creating or acquiring it: each slot's
    /// device and inode, slot 0 first. Above one slot, each regular slot is
    /// also opened read-only for the header check a take makes, so this
    /// refuses what a take refuses.
    pub fn identities(&self) -> io::Result<Vec<String>> {
        let paths = self.slot_paths()?;
        let mut seen: Vec<Identity> = Vec::new();
        for path in &paths {
            let id = named_identity(path)?;
            if seen.contains(&id) {
                return Err(shared_identity());
            }
            if paths.len() > 1 {
                inspect_header(&File::open(path)?)?;
            }
            seen.push(id);
        }
        Ok(seen
            .into_iter()
            .map(|(dev, ino)| format!("{dev}:{ino}"))
            .collect())
    }

    /// Refuse a nested test run before it starts a build: the inherited
    /// marker names slot 0 of the parent's lock, and any slot here that is
    /// that file refuses.
    pub fn check_reentrancy(&self, held: Option<&OsStr>) -> Result<(), LockError> {
        let Some(held) = held else {
            return Ok(());
        };
        for path in self.slot_paths()? {
            match named_identity(&path) {
                Ok(id) => check_parent(Some(held), id)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

/// Slot 0 is `path`; slot i>0 is the sibling named `path`'s file name with
/// `.slot<i>` appended, i in unpadded decimal.
fn slot_paths(path: &Path, slots: u32) -> io::Result<Vec<PathBuf>> {
    if !(1..=MAX_TEST_LOCK_SLOTS).contains(&slots) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "test_lock_slots must be from 1 to 64",
        ));
    }
    let mut paths = vec![path.to_owned()];
    if slots > 1 {
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the test lock path has no file name",
            )
        })?;
        for slot in 1..slots {
            let mut sibling = name.to_owned();
            sibling.push(format!(".slot{slot}"));
            paths.push(path.with_file_name(sibling));
        }
    }
    Ok(paths)
}

fn shared_identity() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "two test lock slots name one file",
    )
}

/// The reason a test lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    TimedOut,
    Reentrant,
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("test lock wait expired (test_lock_wait_s)"),
            Self::Reentrant => f.write_str("this test lock is already held by the parent test run"),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for LockError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The exclusive lock on one slot. The descriptor is close-on-exec and
/// closes on drop.
#[derive(Debug)]
pub struct TestLock {
    file: File,
    identity: String,
    marker: String,
    path: PathBuf,
}

impl TestLock {
    /// The held slot's device and inode.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// Slot 0's device and inode, from the same round: the value a child
    /// run inherits as `MDKG_TEST_LOCK_HELD`. At one slot it is
    /// [`Self::identity`].
    pub fn marker(&self) -> &str {
        &self.marker
    }

    /// The held slot's file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Take the exclusive lock at `path` without publishing holder metadata.
/// The first-launch runner uses this for its separate serialization file.
pub fn take(path: &Path, wait: Duration) -> Result<TestLock, LockError> {
    acquire(
        std::slice::from_ref(&path.to_owned()),
        wait,
        None,
        true,
        false,
    )
}

/// Take any slot of the machine test lock that is free at entry, else
/// wait for one (`pid % slots`) within the bounded wait, and record the
/// accepted holder. `held` is the caller's inherited `MDKG_TEST_LOCK_HELD`.
pub fn take_machine_test_lock(
    spec: &LockSpec,
    entry_point: &str,
    sha: &str,
    held: Option<&OsStr>,
) -> Result<TestLock, LockError> {
    let paths = spec.slot_paths()?;
    let mut guard = acquire(
        &paths,
        spec.wait,
        held,
        !spec.required && !spec.configured_path,
        paths.len() > 1,
    )?;
    validate_holder_file(&guard.file)?;
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let record = format!(
        "{HOLDER_HEADER}pid={}\nentry_point={entry_point:?}\nsha={sha:?}\nstarted_unix_ms={}\n",
        std::process::id(),
        started.as_millis()
    );
    guard.file.rewind()?;
    guard.file.write_all(record.as_bytes())?;
    guard.file.set_len(record.len() as u64)?;
    Ok(guard)
}

/// Under the lock, before any byte changes: an empty file is valid for
/// legacy flock callers, and a nonempty one must start with the complete
/// header. Read at offset 0, whatever the cursor.
fn validate_holder_file(file: &File) -> io::Result<()> {
    if file.metadata()?.len() == 0 {
        return Ok(());
    }
    let mut header = [0; HOLDER_HEADER.len()];
    match file.read_exact_at(&mut header, 0) {
        Ok(()) if header == HOLDER_HEADER.as_bytes() => return Ok(()),
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(e) => return Err(e),
    }
    Err(foreign_file())
}

/// Inspection above one slot, without the lock: every slot is empty, holds
/// a prefix of the header, or starts with it. Holders write the header
/// first, so a holder's own write never fails this.
fn inspect_header(file: &File) -> io::Result<()> {
    inspect_prefix(|buf, offset| file.read_at(buf, offset))
}

// Every error, `Interrupted` included, goes back to the round, whose retry
// checks the one budget first.
fn inspect_prefix(mut read_at: impl FnMut(&mut [u8], u64) -> io::Result<usize>) -> io::Result<()> {
    let mut header = [0; HOLDER_HEADER.len()];
    let mut read = 0;
    while read < header.len() {
        match read_at(&mut header[read..], read as u64)? {
            0 => break,
            n => read += n,
        }
    }
    if HOLDER_HEADER.as_bytes().starts_with(&header[..read]) {
        Ok(())
    } else {
        Err(foreign_file())
    }
}

fn foreign_file() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "refusing to overwrite a nonempty file without a machine test lock header",
    )
}

struct Budget {
    started: Instant,
    wait: Duration,
}

impl Budget {
    fn remaining(&self) -> Result<Duration, LockError> {
        remaining(self.wait, self.started.elapsed())
    }
}

fn remaining(wait: Duration, elapsed: Duration) -> Result<Duration, LockError> {
    wait.checked_sub(elapsed)
        .filter(|left| !left.is_zero())
        .ok_or(LockError::TimedOut)
}

type Identity = (u64, u64);

/// A slot one round took: its descriptor, its index and slot 0's identity.
struct Taken {
    file: File,
    slot: usize,
    marker: Identity,
}

fn acquire(
    paths: &[PathBuf],
    wait: Duration,
    parent_lock: Option<&OsStr>,
    create: bool,
    inspect_headers: bool,
) -> Result<TestLock, LockError> {
    // Keep waits representable on both supported hosts. In particular,
    // recv_timeout treats an overflowing deadline as an unbounded wait.
    if wait.as_secs() > u64::from(u32::MAX) {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "test lock wait is too large").into(),
        );
    }
    let budget = Budget {
        started: Instant::now(),
        wait,
    };
    if create && let Some(parent) = paths[0].parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let (taken, (dev, ino)) = acquire_current(
        || budget.remaining(),
        || round(paths, create, parent_lock, inspect_headers, &budget),
    )?;
    let (marker_dev, marker_ino) = taken.marker;
    Ok(TestLock {
        file: taken.file,
        identity: format!("{dev}:{ino}"),
        marker: format!("{marker_dev}:{marker_ino}"),
        path: paths[taken.slot].clone(),
    })
}

/// One round: inspect and open every slot, take the first that is free
/// without blocking, else block on slot `pid % N` through the one waiter,
/// then report the taken slot's name for the caller's recheck. A stale
/// result makes [`acquire_current`] start the next round from inspection.
fn round(
    paths: &[PathBuf],
    create: bool,
    parent_lock: Option<&OsStr>,
    inspect_headers: bool,
    budget: &Budget,
) -> Result<(Taken, Identity, Option<Identity>), LockError> {
    let mut slots: Vec<(File, Identity)> = Vec::with_capacity(paths.len());
    for (slot, path) in paths.iter().enumerate() {
        let file = open_lock(path, create, budget)?;
        let Some(id) = opened_identity(&file)? else {
            // Already unlinked: the same missing-name result as a stale waiter.
            let meta = file.metadata()?;
            let id = (meta.dev(), meta.ino());
            return Ok((
                Taken {
                    file,
                    slot,
                    marker: id,
                },
                id,
                None,
            ));
        };
        check_parent(parent_lock, id)?;
        if slots.iter().any(|(_, seen)| *seen == id) {
            return Err(shared_identity().into());
        }
        if inspect_headers {
            inspect_header(&file)?;
        }
        slots.push((file, id));
    }
    let marker = slots[0].1;
    let mut free = None;
    for (slot, (file, _)) in slots.iter().enumerate() {
        if lock_file(file, Wait::Try)? {
            free = Some(slot);
            break;
        }
    }
    let (slot, file, opened) = match free {
        Some(slot) => {
            let (file, opened) = slots.swap_remove(slot);
            (slot, file, opened)
        }
        None => {
            let slot = blocking_slot(std::process::id(), slots.len());
            let (file, opened) = slots.swap_remove(slot);
            drop(slots);
            let locked = lock_within(
                move || {
                    #[cfg(test)]
                    tests::observe_signal_fixture_wait(&file)?;
                    lock_file(&file, Wait::Block).map(|_| file)
                },
                budget,
            )?;
            (slot, locked, opened)
        }
    };
    let current = recheck(&paths[slot], &file)?;
    Ok((Taken { file, slot, marker }, opened, current))
}

/// The slot a take blocks on when every slot was busy at entry.
fn blocking_slot(pid: u32, slots: usize) -> usize {
    usize::try_from(pid).unwrap_or(0) % slots
}

#[derive(Clone, Copy)]
enum Wait {
    Try,
    Block,
}

/// The machine-lock owner's one lock site: a blocking `lock`, or a
/// non-blocking `try_lock` that answers false when another descriptor
/// holds the file.
#[expect(
    clippy::disallowed_methods,
    reason = "the machine-lock owner performs the blocking file acquisition"
)]
fn lock_file(file: &File, wait: Wait) -> io::Result<bool> {
    match wait {
        Wait::Block => file.lock().map(|()| true),
        Wait::Try => match file.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        },
    }
}

fn acquire_current<T>(
    check_budget: impl Fn() -> Result<Duration, LockError>,
    mut attempt: impl FnMut() -> Result<(T, Identity, Option<Identity>), LockError>,
) -> Result<(T, Identity), LockError> {
    loop {
        check_budget()?;
        let (locked, opened, current) = match attempt() {
            Err(LockError::Io(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        check_budget()?;
        if current == Some(opened) {
            return Ok((locked, opened));
        }
    }
}

/// An opened descriptor's identity, or None when it was unlinked before
/// this look; refuses anything but a single-link regular file.
fn opened_identity(file: &File) -> io::Result<Option<Identity>> {
    let meta = file.metadata()?;
    if meta.nlink() == 0 {
        return Ok(None);
    }
    regular_identity(&meta).map(Some)
}

fn regular_identity(meta: &std::fs::Metadata) -> io::Result<Identity> {
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the lock must be a single-link regular file",
        ));
    }
    Ok((meta.dev(), meta.ino()))
}

fn named_identity(path: &Path) -> io::Result<Identity> {
    regular_identity(&std::fs::symlink_metadata(path)?)
}

fn open_lock(path: &Path, create: bool, budget: &Budget) -> Result<File, LockError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    loop {
        budget.remaining()?;
        match named_identity(path) {
            Ok(_) => match options.open(path) {
                Err(e) if create && e.kind() == io::ErrorKind::NotFound => continue,
                result => return Ok(result?),
            },
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                match options.clone().create_new(true).open(path) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    result => return Ok(result?),
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

// The opened file may have been unlinked while flock was waiting.
fn recheck(path: &Path, locked: &File) -> io::Result<Option<Identity>> {
    let named = match named_identity(path) {
        Ok(id) => id,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = locked.metadata()?;
    if meta.nlink() == 0 {
        return Ok(None);
    }
    regular_identity(&meta)?;
    Ok(Some(named))
}

fn check_parent(held: Option<&OsStr>, (dev, ino): (u64, u64)) -> Result<(), LockError> {
    if held.is_some_and(|held| held == OsStr::new(&format!("{dev}:{ino}"))) {
        return Err(LockError::Reentrant);
    }
    Ok(())
}

fn lock_within<T: Send + 'static>(
    lock: impl FnOnce() -> io::Result<T> + Send + 'static,
    budget: &Budget,
) -> Result<T, LockError> {
    budget.remaining()?;
    let receive = spawn_waiter(lock)?;
    match receive.recv_timeout(budget.remaining()?) {
        Ok(file) => Ok(file?),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(LockError::TimedOut),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("the lock waiter ended").into())
        }
    }
}

fn spawn_waiter<T: Send + 'static>(
    lock: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<mpsc::Receiver<io::Result<T>>> {
    let (send, receive) = mpsc::sync_channel(0);
    drop(std::thread::Builder::new().spawn(move || {
        // Only a live caller may accept the descriptor. A disconnected
        // receiver drops the unsent result, including any acquired lock.
        let _ = send.send(lock());
    })?);
    Ok(receive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn unlink_during_wait_retries_until_the_opened_inode_is_current() {
        let mut attempts = [
            ("unlinked", (1, 10), None),
            ("replaced", (1, 11), Some((1, 12))),
            ("current", (1, 12), Some((1, 12))),
        ]
        .into_iter();
        let lock = acquire_current(
            || Ok(Duration::from_secs(5)),
            || {
                Ok(attempts
                    .next()
                    .expect("a rejection must retry on the current path"))
            },
        )
        .unwrap();
        assert_eq!(lock, ("current", (1, 12)));
    }

    #[test]
    fn recheck_uses_the_named_entry_and_retries_on_a_real_replacement() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("lock-recheck-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("lock");
        let old = dir.join("old");
        let original = File::create_new(&path).unwrap();
        let original_id = regular_identity(&original.metadata().unwrap()).unwrap();

        // A link to the very same descriptor would pass a following stat.
        fs::rename(&path, &old).unwrap();
        std::os::unix::fs::symlink(&old, &path).unwrap();
        assert_eq!(
            recheck(&path, &original).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_file(&path).unwrap();
        fs::rename(&old, &path).unwrap();
        let mut attempts = 0;
        let (_, accepted) = acquire_current(
            || Ok(Duration::from_secs(1)),
            || {
                let file = File::open(&path)?;
                let opened = regular_identity(&file.metadata()?)?;
                attempts += 1;
                if attempts == 1 {
                    fs::rename(&path, &old)?;
                    File::create_new(&path)?;
                }
                let current = recheck(&path, &file)?;
                Ok((file, opened, current))
            },
        )
        .unwrap();
        assert_eq!(attempts, 2);
        assert_ne!(accepted, original_id);
        assert_eq!(accepted, named_identity(&path).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replacement_before_first_descriptor_stat_retries_the_open() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("lock-open-retry-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("lock");
        let first = File::create_new(&path).unwrap();
        let next = dir.join("next");
        File::create_new(&next).unwrap();
        fs::rename(&next, &path).unwrap();
        assert_eq!(first.metadata().unwrap().nlink(), 0);
        // The unlinked descriptor reads as stale, which retries the round.
        assert_eq!(opened_identity(&first).unwrap(), None);
        let budget = Budget {
            started: Instant::now(),
            wait: Duration::from_secs(5),
        };
        let paths = [path.clone()];
        let result = acquire_current(
            || budget.remaining(),
            || round(&paths, false, None, false, &budget),
        );
        let expected = named_identity(&path).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(result.unwrap().1, expected);
    }

    #[test]
    fn slot_files_are_siblings_named_with_a_slot_suffix() {
        use std::os::unix::ffi::OsStrExt as _;
        let paths = slot_paths(Path::new("/x/machine-tests.lock"), 3).unwrap();
        assert_eq!(
            paths,
            [
                PathBuf::from("/x/machine-tests.lock"),
                PathBuf::from("/x/machine-tests.lock.slot1"),
                PathBuf::from("/x/machine-tests.lock.slot2"),
            ]
        );
        let raw = Path::new(OsStr::from_bytes(b"/x/l\xffk"));
        let names = slot_paths(raw, 2).unwrap();
        assert_eq!(names[0], raw);
        assert_eq!(names[1].as_os_str().as_bytes(), b"/x/l\xffk.slot1");
        assert_eq!(slot_paths(raw, 1).unwrap(), [raw.to_owned()]);
        for bad in [0, 65] {
            assert_eq!(
                slot_paths(raw, bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(slot_paths(Path::new("/"), 2).is_err());
    }

    #[test]
    fn a_take_blocks_on_its_pid_modulo_the_slot_count() {
        assert_eq!(blocking_slot(100, 3), 1);
        assert_eq!(blocking_slot(103, 3), 1);
        assert_eq!(blocking_slot(101, 3), 2);
        assert_eq!(blocking_slot(7, 1), 0);
    }

    // F1: an interrupted read during inspection goes back to the round, whose
    // retry checks the budget, instead of looping here.
    #[test]
    fn an_interrupted_inspection_read_returns_to_the_round() {
        let mut reads = 0;
        let error = inspect_prefix(|_, _| {
            reads += 1;
            Err(io::Error::from(io::ErrorKind::Interrupted))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(reads, 1);
    }

    #[test]
    fn holder_validation_reads_at_offset_zero_and_needs_the_whole_header() {
        use std::io::SeekFrom;
        let dir = std::env::temp_dir().join(format!("lock-header-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lock");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        validate_holder_file(&file).unwrap();
        inspect_header(&file).unwrap();
        file.write_all(b"mdkg-").unwrap();
        // A prefix passes inspection but fails under the lock.
        inspect_header(&file).unwrap();
        assert_eq!(
            validate_holder_file(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        file.set_len(0).unwrap();
        file.write_all_at(format!("{HOLDER_HEADER}pid=1\n").as_bytes(), 0)
            .unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        validate_holder_file(&file).unwrap();
        inspect_header(&file).unwrap();
        file.write_all_at(b"x", 0).unwrap();
        assert!(inspect_header(&file).is_err());
        assert!(validate_holder_file(&file).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_acquisition_retries_against_the_original_budget() {
        let mut checks = 0;
        let calls = Cell::new(0);
        let result = acquire_current(
            || {
                let n = calls.get() + 1;
                calls.set(n);
                if n == 3 {
                    Err(LockError::TimedOut)
                } else {
                    Ok(Duration::from_secs(1))
                }
            },
            || {
                checks += 1;
                Err::<((), Identity, Option<Identity>), _>(
                    io::Error::from(io::ErrorKind::Interrupted).into(),
                )
            },
        );
        assert!(matches!(result, Err(LockError::TimedOut)));
        assert_eq!(checks, 2);
    }

    #[test]
    fn replacement_and_identity_validation_spend_one_deadline() {
        let elapsed = Cell::new(Duration::ZERO);
        let limit = Duration::from_secs(5);
        let mut attempts = [
            (Duration::from_secs(3), (1, 10), Some((1, 11))),
            (limit, (1, 11), Some((1, 11))),
        ]
        .into_iter();
        let result = acquire_current(
            || remaining(limit, elapsed.get()),
            || {
                let (now, opened, current) = attempts.next().unwrap();
                elapsed.set(now);
                Ok(((), opened, current))
            },
        );
        assert!(matches!(result, Err(LockError::TimedOut)));
        assert_eq!(attempts.len(), 0);
    }

    struct Held {
        owned: Arc<AtomicBool>,
        released: mpsc::Sender<()>,
    }

    impl Drop for Held {
        fn drop(&mut self) {
            self.owned.store(false, Ordering::Release);
            let _ = self.released.send(());
        }
    }

    // Armed only by the re-executed signal fixture, in its own process.
    static OBSERVE_WAIT: AtomicBool = AtomicBool::new(false);
    const WAITING: &str = "fixture waiting on a contended descriptor";

    #[expect(
        clippy::disallowed_methods,
        reason = "the leaf fixture confirms contention on the waiter's actual descriptor"
    )]
    pub(super) fn observe_signal_fixture_wait(file: &File) -> io::Result<()> {
        if OBSERVE_WAIT.load(Ordering::Acquire) {
            match file.try_lock() {
                Ok(()) => file.unlock()?,
                Err(std::fs::TryLockError::WouldBlock) => {
                    let mut stdout = io::stdout().lock();
                    writeln!(stdout, "{WAITING}")?;
                    stdout.flush()?;
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        Ok(())
    }

    #[test]
    fn signal_fixture_child() {
        let Some(path) = std::env::var_os("MDKG_LOCK_SIGNAL_FIXTURE") else {
            return;
        };
        OBSERVE_WAIT.store(true, Ordering::Release);
        let spec = LockSpec {
            path: path.into(),
            wait: Duration::from_secs(10),
            slots: 1,
            required: true,
            configured_path: true,
            configured_wait: false,
            configured_slots: false,
        };
        take_machine_test_lock(&spec, "signal fixture", "fixture", None).unwrap();
    }

    #[test]
    fn signals_interrupt_a_contended_wait_before_a_holder_is_published() {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::{Command, Stdio};

        let path = std::env::temp_dir().join(format!("mdkg-lock-signal-{}", std::process::id()));
        File::create_new(&path).unwrap();
        let worker = || {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "tests::signal_fixture_child",
                "--nocapture",
                "--quiet",
            ])
            .env("MDKG_LOCK_SIGNAL_FIXTURE", &path)
            .stdout(Stdio::piped());
            cmd
        };
        let outer = take(&path, Duration::from_secs(5)).unwrap();
        for (signal, number) in [("-INT", 2), ("-TERM", 15)] {
            let mut child = worker().spawn().unwrap();
            let ready = BufReader::new(child.stdout.take().unwrap())
                .lines()
                .any(|line| line.unwrap() == WAITING);
            if ready {
                assert!(
                    Command::new("kill")
                        .args([signal, &child.id().to_string()])
                        .status()
                        .unwrap()
                        .success()
                );
            }
            let status = child.wait().unwrap();
            assert!(ready, "child ended before reaching contention: {status}");
            assert_eq!(status.signal(), Some(number));
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        }
        drop(outer);
        // Negative control: this same child can acquire, but cannot report a wait.
        let free = worker().output().unwrap();
        assert!(free.status.success(), "{free:?}");
        assert!(
            !String::from_utf8(free.stdout)
                .unwrap()
                .lines()
                .any(|l| l == WAITING)
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("signal fixture")
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn late_waiter_releases_before_the_third_attempt() {
        let (unlock_first, first_unlocked) = mpsc::channel();
        let (released, late_released) = mpsc::channel();
        let owned = Arc::new(AtomicBool::new(true));
        let late_owner = Arc::clone(&owned);
        let waiter = spawn_waiter(move || {
            first_unlocked.recv().expect("release the original holder");
            assert!(!late_owner.swap(true, Ordering::AcqRel));
            Ok(Held {
                owned: late_owner,
                released,
            })
        })
        .unwrap();
        assert!(matches!(
            waiter.recv_timeout(Duration::ZERO),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(waiter);
        owned.store(false, Ordering::Release);
        unlock_first.send(()).unwrap();

        // Observe the abandoned handoff's destructor before admitting C.
        late_released.recv_timeout(Duration::from_secs(5)).unwrap();
        let third = Budget {
            started: Instant::now(),
            wait: Duration::from_secs(5),
        };
        let third_owner = Arc::clone(&owned);
        let (released, _third_released) = mpsc::channel();
        let guard = lock_within(
            move || {
                assert!(!third_owner.swap(true, Ordering::AcqRel));
                Ok(Held {
                    owned: third_owner,
                    released,
                })
            },
            &third,
        )
        .unwrap();
        assert!(owned.load(Ordering::Acquire));
        drop(guard);
    }

    fn slot_spec(path: PathBuf, slots: u32, wait: Duration) -> LockSpec {
        LockSpec {
            path,
            wait,
            slots,
            required: true,
            configured_path: true,
            configured_wait: true,
            configured_slots: true,
        }
    }

    /// A fresh folder with a three-slot lock's files made empty.
    fn three_slots(name: &str) -> (PathBuf, Vec<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("mdkg-lock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let paths = slot_paths(&dir.join("test.lock"), 3).unwrap();
        for path in &paths {
            File::create_new(path).unwrap();
        }
        (dir, paths)
    }

    fn id_of(path: &Path) -> String {
        let (dev, ino) = named_identity(path).unwrap();
        format!("{dev}:{ino}")
    }

    /// Re-executed by the slot tests: one take of a three-slot lock, which
    /// reports its wait (through the waiter's observer) and how it ended.
    #[test]
    fn slot_fixture_child() {
        let Some(path) = std::env::var_os("MDKG_LOCK_SLOT_FIXTURE") else {
            return;
        };
        let wait: u64 = std::env::var("MDKG_LOCK_SLOT_WAIT_MS")
            .unwrap()
            .parse()
            .unwrap();
        OBSERVE_WAIT.store(true, Ordering::Release);
        let spec = slot_spec(path.into(), 3, Duration::from_millis(wait));
        // The waiter thread reports its wait on stdout, so take first.
        let taken = take_machine_test_lock(&spec, "slot fixture", "fixture", None);
        let mut stdout = io::stdout().lock();
        match &taken {
            Ok(lock) => writeln!(stdout, "held {}", lock.identity()).unwrap(),
            Err(LockError::TimedOut) => writeln!(stdout, "timed out").unwrap(),
            Err(e) => writeln!(stdout, "failed {e}").unwrap(),
        }
        stdout.flush().unwrap();
        drop(stdout);
        // A holder keeps its slot until the parent says to stop.
        if std::env::var_os("MDKG_LOCK_SLOT_HOLD").is_some() {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
        }
        drop(taken);
    }

    struct SlotChild {
        child: std::process::Child,
        lines: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
    }

    impl SlotChild {
        fn start(path: &Path, wait_ms: u64) -> Self {
            Self::spawn(path, wait_ms, false)
        }

        /// A child that holds what it takes until [`Self::release`].
        fn holder(path: &Path) -> Self {
            Self::spawn(path, 5_000, true)
        }

        fn spawn(path: &Path, wait_ms: u64, hold: bool) -> Self {
            use std::io::BufRead as _;
            use std::process::{Command, Stdio};
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "tests::slot_fixture_child",
                    "--nocapture",
                    "--quiet",
                ])
                .env("MDKG_LOCK_SLOT_FIXTURE", path)
                .env("MDKG_LOCK_SLOT_WAIT_MS", wait_ms.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            if hold {
                command.env("MDKG_LOCK_SLOT_HOLD", "1");
            }
            let mut child = command.spawn().unwrap();
            let lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
            Self { child, lines }
        }

        fn release(&mut self) {
            writeln!(self.child.stdin.take().unwrap(), "stop").unwrap();
        }

        /// The next fixture line, skipping the test harness's own output.
        fn next(&mut self) -> String {
            self.lines
                .by_ref()
                .map(Result::unwrap)
                .find(|l| {
                    l == WAITING
                        || l.starts_with("held ")
                        || l == "timed out"
                        || l.starts_with("failed ")
                })
                .expect("the fixture reports")
        }

        fn chosen(&self) -> usize {
            blocking_slot(self.child.id(), 3)
        }

        fn finish(mut self) {
            assert!(self.child.wait().unwrap().success());
        }
    }

    // R2 (F4): three independent holder processes get three distinct slots
    // without waiting; a fourth process waits on its chosen slot, misses
    // another slot freed meanwhile (the accepted cost), and gets the chosen
    // slot when its holder releases it.
    #[test]
    fn three_holder_processes_and_a_fourth_that_waits_on_its_chosen_slot() {
        let (dir, paths) = three_slots("procs");
        let mut holders: Vec<_> = (0..3)
            .map(|_| {
                let mut holder = SlotChild::holder(&paths[0]);
                let line = holder.next();
                let id = line.strip_prefix("held ").expect("a holder takes a slot");
                let slot = paths.iter().position(|p| id_of(p) == id).unwrap();
                (slot, holder)
            })
            .collect();
        let mut slots: Vec<_> = holders.iter().map(|(slot, _)| *slot).collect();
        slots.sort_unstable();
        assert_eq!(slots, [0, 1, 2]);
        let mut fourth = SlotChild::start(&paths[0], 20_000);
        assert_eq!(fourth.next(), WAITING);
        let chosen = fourth.chosen();
        let other = (chosen + 1) % 3;
        let mut release = |slot: usize| {
            let at = holders.iter().position(|(s, _)| *s == slot).unwrap();
            let (_, mut holder) = holders.remove(at);
            holder.release();
            holder.finish();
        };
        release(other);
        let short = slot_spec(paths[0].clone(), 3, Duration::from_millis(500));
        let free = take_machine_test_lock(&short, "free", "fixture", None).unwrap();
        assert_eq!(free.identity(), id_of(&paths[other]));
        drop(free);
        release(chosen);
        assert_eq!(fourth.next(), format!("held {}", id_of(&paths[chosen])));
        fourth.finish();
        for (_, mut holder) in holders {
            holder.release();
            holder.finish();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    // R2: three takes in one process get three distinct slots without
    // waiting; a fourth times out without touching any record; a waiting
    // process misses a slot freed meanwhile and gets its chosen slot.
    #[test]
    fn free_slots_are_taken_at_entry_and_a_fourth_waits_on_its_chosen_slot() {
        let (dir, paths) = three_slots("fourth");
        let spec = slot_spec(paths[0].clone(), 3, Duration::from_secs(5));
        let mut held: Vec<_> = (0..3)
            .map(|_| take_machine_test_lock(&spec, "holder", "fixture", None).unwrap())
            .collect();
        let mut ids: Vec<_> = held.iter().map(|l| l.identity().to_owned()).collect();
        ids.sort();
        let mut expected = spec.identities().unwrap();
        expected.sort();
        assert_eq!(ids, expected);
        let records: Vec<_> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert!(
            records
                .iter()
                .all(|r| r.starts_with(HOLDER_HEADER.as_bytes()))
        );
        let short = slot_spec(paths[0].clone(), 3, Duration::from_millis(50));
        assert!(matches!(
            take_machine_test_lock(&short, "late", "fixture", None),
            Err(LockError::TimedOut)
        ));
        let after: Vec<_> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert_eq!(after, records);

        let mut fourth = SlotChild::start(&paths[0], 20_000);
        assert_eq!(fourth.next(), WAITING);
        let chosen = fourth.chosen();
        let other = (chosen + 1) % 3;
        let at = |held: &[TestLock], slot: usize| {
            held.iter().position(|l| l.path() == paths[slot]).unwrap()
        };
        drop(held.remove(at(&held, other)));
        // The waiter stays on its chosen slot; the freed one is free.
        let free = take_machine_test_lock(&short, "free", "fixture", None).unwrap();
        assert_eq!(free.identity(), id_of(&paths[other]));
        drop(free);
        drop(held.remove(at(&held, chosen)));
        assert_eq!(fourth.next(), format!("held {}", id_of(&paths[chosen])));
        fourth.finish();
        let record = std::fs::read_to_string(&paths[chosen]).unwrap();
        assert!(record.contains("entry_point=\"slot fixture\""), "{record}");
        drop(held);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // R2: with slots 0 and 2 held throughout, a take gets slot 1 at once,
    // and only the taken slot gets a holder record.
    #[test]
    fn a_free_slot_is_taken_without_waiting_and_only_it_gets_a_record() {
        let (dir, paths) = three_slots("free");
        let h0 = take(&paths[0], Duration::from_secs(5)).unwrap();
        let h2 = take(&paths[2], Duration::from_secs(5)).unwrap();
        let spec = slot_spec(paths[0].clone(), 3, Duration::from_secs(30));
        let started = Instant::now();
        let lock = take_machine_test_lock(&spec, "middle", "fixture", None).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(lock.identity(), id_of(&paths[1]));
        assert_eq!(lock.path(), paths[1]);
        assert_eq!(lock.marker(), id_of(&paths[0]));
        assert_eq!(std::fs::metadata(&paths[0]).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(&paths[2]).unwrap().len(), 0);
        assert!(
            std::fs::read(&paths[1])
                .unwrap()
                .starts_with(HOLDER_HEADER.as_bytes())
        );
        drop((lock, h0, h2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // D13: a stale acquisition (the blocked-on inode replaced under its
    // name) never writes the stale file. While the old inode stays held the
    // waiter times out though the replacement is free; once it is released,
    // the next round starts from inspection and takes the first free slot.
    #[test]
    fn a_stale_acquisition_restarts_from_inspection_in_both_orders() {
        for released in [false, true] {
            let (dir, paths) = three_slots(if released { "stale-r" } else { "stale-h" });
            let mut held: Vec<_> = paths
                .iter()
                .map(|p| Some(take(p, Duration::from_secs(5)).unwrap()))
                .collect();
            let wait = if released { 20_000 } else { 1_500 };
            let mut child = SlotChild::start(&paths[0], wait);
            assert_eq!(child.next(), WAITING);
            let chosen = child.chosen();
            let old = dir.join("old");
            std::fs::rename(&paths[chosen], &old).unwrap();
            File::create_new(&paths[chosen]).unwrap();
            if released {
                // F3: the replacement stays held, so only a round that
                // reopens every slot can find the other slot freed.
                let replacement = take(&paths[chosen], Duration::from_secs(5)).unwrap();
                let other = (chosen + 1) % 3;
                drop(held[other].take());
                drop(held[chosen].take());
                assert_eq!(child.next(), format!("held {}", id_of(&paths[other])));
                assert_eq!(std::fs::metadata(&paths[chosen]).unwrap().len(), 0);
                drop(replacement);
            } else {
                assert_eq!(child.next(), "timed out");
                assert_eq!(std::fs::metadata(&paths[chosen]).unwrap().len(), 0);
            }
            child.finish();
            assert_eq!(std::fs::metadata(&old).unwrap().len(), 0);
            drop(held);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
