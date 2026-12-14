//! The doorbell: waiters on the store wake when a commit lands, instead of
//! polling it.
//!
//! Each waiter binds a Unix datagram socket of its own in the doorbell
//! folder beside the store (`<store's folder>/wake/`). Every writable store
//! connection carries SQLite hooks ([`install`]): the commit hook notes the
//! store, and the WAL hook, which SQLite calls once the commit is in the
//! WAL and the write lock is released, sends one byte to every socket in
//! that folder ([`ring`]). The byte carries nothing: a woken waiter reads
//! the store again, which stays the only source of truth.
//!
//! Rings are targeted. A mail waiter arms for one mailbox
//! ([`Waiter::arm_for`]), and its socket's name carries a hash of it; any
//! other waiter (`msg watch`, and every waiter of an earlier build) is a
//! watcher. A commit the store attributes ([`attribute`]) rings the
//! waiters of the mailboxes it delivered to, plus every watcher; one that
//! delivered nothing rings the watchers only. A delivery to a role's
//! mailbox rings the waiters of the role and of each actor holding it
//! ([`delivered_to_role`]). Every other commit (one no code attributed, or
//! a write that may show a waiter mail without delivering it, as taking a
//! role does) rings everyone, as [`ring`] does. Mail becomes visible only
//! by a delivery, a role taken, or a store replaced or upgraded, so a
//! targeted ring misses no waiter that has mail. A ring reaches every
//! socket it wants, however many: with no safety poll by default, a waiter
//! a ring skipped would sleep until the next ring that reached it.
//! [`stats`] counts what each commit rang, and [`health`] how this
//! process's waits were woken and whether its latest waiter polls.
//!
//! [`wait_for`] is the whole sequence: arm, then check the store, then
//! block. A commit after the arm rings a socket that exists, so its byte
//! waits in the queue and the block returns at once; a commit before it
//! was visible to the check. So no wake is lost. An idle block wakes for
//! nothing else: no timer, unless the caller supplies a safety interval
//! (off by default). A writer that doesn't ring (a build
//! from before the doorbell, a program outside this library, or a sandbox
//! that refuses the send) is caught by the next ring instead: a supervisor
//! rings once after each turn it runs, since a sandboxed agent's writes
//! happen inside one, and a store replaced under a waiter is seen at the
//! ring that follows (the restore rings). A machine whose writers can't
//! ring otherwise sets the safety poll. When a look after it finds what no
//! ring announced, the waiter says so once ([`Note::Missed`]) and polls
//! for the rest of its wait.
//!
//! The folder is made 0700 and used only while it is a real folder (no
//! link) of the store folder's owner, closed to everyone else. A process
//! running `--read-only` makes nothing: it binds only in a folder that is
//! already there.
//!
//! A socket's path must fit the OS's `sun_path` (104 bytes on macOS). When
//! the folder beside the store is too deep for that (a repository path of
//! more than about 80 bytes), the doorbell is a short folder instead
//! ([`place`]): `mdkg-wake-<hash of the store's folder>` under the user's
//! runtime folder (`$XDG_RUNTIME_DIR`, else `$TMPDIR`, else
//! `/tmp/mdkg-<uid>`), the first whose socket paths fit. The first waiter
//! to arm makes it and names it in a record beside the store
//! ([`RECORD`]), so every waiter and writer of the store uses that one
//! folder whatever its own environment says. The short folder and the
//! record are checked as the folder beside the store is: never through a
//! link, owned by the store folder's owner, the folder closed to others.
//!
//! Arming never fails. Where a socket can't be bound (not Unix, a folder
//! that can't be made or isn't private, no folder whose socket paths fit,
//! a sandbox that refuses it, or [`MODE_ENV`]` = poll`), the waiter polls
//! and says why ([`Note::Polling`]). So does one whose socket keeps failing
//! to receive. A polling waiter backs off while nothing is found: its first
//! look comes after [`POLL_ENV`] (1 s by default), and each look that
//! finds nothing doubles the gap, up to [`POLL_MAX_ENV`] (30 s by
//! default); a find starts it again from the first gap.
//!
//! Nothing makes mail visible by time alone (role expiry and purges only
//! hide it), so a waiter needs no timed look.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::net::UnixDatagram;

/// `poll` turns the doorbell off: every waiter polls.
pub const MODE_ENV: &str = "MDKG_WAKE";
/// How soon a polling waiter first looks, in milliseconds; 1 000 by default.
pub const POLL_ENV: &str = "MDKG_WAIT_POLL_MS";
/// The longest gap a polling waiter backs off to while it finds nothing,
/// in milliseconds; 30 000 by default, and never less than [`POLL_ENV`]'s.
pub const POLL_MAX_ENV: &str = "MDKG_WAIT_POLL_MAX_MS";
/// The file beside the store that names its short doorbell folder, when
/// the folder beside it is too deep for a socket path.
pub const RECORD: &str = "wake.folder";

const POLL_DEFAULT: Duration = Duration::from_secs(1);
const POLL_MAX_DEFAULT: Duration = Duration::from_secs(30);
/// The longest record of a short folder that is read.
const MOST_RECORD: u64 = 4096;
/// With a stop predicate, how often a block asks it.
const STOP_SLICE: Duration = Duration::from_millis(200);
/// The longest one receive blocks for: a block with no timer and a far
/// deadline is a run of these.
const MOST_BLOCK: Duration = Duration::from_secs(86_400);
/// The most entries a scan of the doorbell folder looks at (a count, a
/// sweep). A ring sends to every socket it wants, with no cap.
const MOST_SCANNED: usize = 256;
/// A WAL holding this many pages is checkpointed after the commit, as
/// SQLite's own automatic checkpoint does (the WAL hook replaces it).
const CHECKPOINT_PAGES: std::ffi::c_int = 1000;
/// The longest socket path: `sun_path` holds 104 bytes on macOS and 108 on
/// Linux, with the trailing NUL. A waiter whose path is longer polls.
const MOST_PATH: usize = 103;
/// The most rings one wake takes off its queue: more only cost another look.
const MOST_DRAINED: usize = 64;
/// Receive errors in a row after which a waiter gives up on its socket.
const MOST_FAILURES: u32 = 3;
/// A socket's name: `w` and 16 hex digits. A watcher's are lowercase; a
/// mail waiter's are `A`, 7 digits of its mailbox's hash and 8 of its own,
/// in uppercase, which earlier builds ring and sweep as any other.
const NAME_LEN: usize = 17;
/// The bits of a mailbox's hash a mail waiter's socket name carries.
const KEY_MASK: u64 = 0x0FFF_FFFF;

/// The doorbell folder beside the store at `store`: `wake` in its folder.
/// Stores in one folder share it, which costs a waiter only a wake with
/// nothing new. When it is too deep for a socket path, the store's
/// doorbell is a short folder instead ([`place`]).
pub fn folder(store: &Path) -> PathBuf {
    match store.parent() {
        Some(p) => p.join("wake"),
        None => PathBuf::from("wake"),
    }
}

/// Whether sockets in `dir` fit the OS's socket path limit.
fn fits(dir: &Path) -> bool {
    dir.as_os_str().len() + 1 + NAME_LEN <= MOST_PATH
}

/// The record beside the store at `store` that names its short folder.
fn record_path(store: &Path) -> PathBuf {
    match store.parent() {
        Some(p) => p.join(RECORD),
        None => PathBuf::from(RECORD),
    }
}

/// Where the doorbell of a store is, as [`place`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// `wake` beside the store ([`folder`]).
    Beside(PathBuf),
    /// The short folder the store's record names, since sockets beside
    /// the store would be too long; `beside` is that folder.
    Short { folder: PathBuf, beside: PathBuf },
    /// No doorbell folder: waiters poll, for this reason.
    Polling(String),
}

impl Place {
    /// The folder waiters bind in, when there is one.
    pub fn folder(&self) -> Option<&Path> {
        match self {
            Self::Beside(f) | Self::Short { folder: f, .. } => Some(f),
            Self::Polling(_) => None,
        }
    }

    /// One line for people: where the doorbell is, or why waiters poll.
    pub fn describe(&self) -> String {
        match self {
            Self::Beside(f) => format!("doorbell folder {}", f.display()),
            Self::Short { folder, beside } => format!(
                "doorbell folder {} (sockets in {} would be {} bytes, more than the OS allows)",
                folder.display(),
                beside.display(),
                beside.as_os_str().len() + 1 + NAME_LEN
            ),
            Self::Polling(why) => format!("no doorbell, waiters poll: {why}"),
        }
    }
}

/// Where the doorbell of the store at `store` is, read without making
/// anything: the folder beside the store, or the short folder its record
/// names (as a waiter that armed made it). A folder that isn't there yet,
/// or isn't private, is a reason waiters poll; a waiter that arms makes it.
pub fn place(store: &Path) -> Place {
    #[cfg(unix)]
    {
        if std::env::var(MODE_ENV).is_ok_and(|v| v == "poll") {
            return Place::Polling(format!("{MODE_ENV}=poll"));
        }
        let owner = store_owner(store);
        let found = match find(store) {
            Ok(found) => found,
            Err(why) => return Place::Polling(why),
        };
        let dir = found.folder().map(Path::to_path_buf);
        match dir {
            Some(dir) if usable(&dir, owner) => found,
            Some(dir) if std::fs::symlink_metadata(&dir).is_err() => Place::Polling(format!(
                "{} isn't there yet (the first waiter to arm makes it)",
                dir.display()
            )),
            Some(dir) => Place::Polling(format!(
                "{} isn't a private folder of the store's owner",
                dir.display()
            )),
            None => found,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = store;
        Place::Polling("the doorbell needs Unix sockets".into())
    }
}

/// The owner of the store's folder: the doorbell's folders must be its.
#[cfg(unix)]
fn store_owner(store: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    store
        .parent()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.uid())
}

/// Whether `dir`, read without following a link, is a private folder of
/// `owner`.
#[cfg(unix)]
fn usable(dir: &Path, owner: Option<u32>) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| private(&m, owner))
}

/// The doorbell folder of the store, made or not: beside it when sockets
/// fit there, else the one its record names. Makes nothing.
#[cfg(unix)]
fn find(store: &Path) -> Result<Place, String> {
    let beside = folder(store);
    if fits(&beside) {
        return Ok(Place::Beside(beside));
    }
    let too_long = too_long(&beside);
    match read_record(store, store_owner(store)) {
        Ok(Some(folder)) => Ok(Place::Short { folder, beside }),
        Ok(None) => Err(format!(
            "{too_long}, and no short folder is recorded yet (the first waiter to arm makes one)"
        )),
        Err(why) => Err(format!("{too_long}, and {why}")),
    }
}

/// Why the folder beside the store can't hold sockets.
fn too_long(beside: &Path) -> String {
    format!(
        "a socket in {} would be {} bytes, more than the OS allows",
        beside.display(),
        beside.as_os_str().len() + 1 + NAME_LEN
    )
}

/// The short folder the store's record names: `None` without a record. A
/// record that is a link, isn't the store owner's, or names a folder whose
/// sockets wouldn't fit, is a reason, never followed. It is opened without
/// blocking, so a FIFO left at its name is refused, never waited on.
#[cfg(unix)]
fn read_record(store: &Path, owner: Option<u32>) -> Result<Option<PathBuf>, String> {
    use std::io::Read;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = record_path(store);
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()) => {
            return Err(format!(
                "its record {} is a link, never followed",
                path.display()
            ));
        }
        Err(e) => return Err(format!("its record {} can't be read: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("its record {} can't be read: {e}", path.display()))?;
    if !meta.is_file() || Some(meta.uid()) != owner {
        return Err(format!(
            "its record {} isn't a file of the store's owner",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(MOST_RECORD)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("its record {} can't be read: {e}", path.display()))?;
    while bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    let folder = PathBuf::from(std::ffi::OsString::from_vec(bytes));
    if !folder.is_absolute() || !fits(&folder) {
        return Err(format!(
            "its record {} names no folder whose sockets fit",
            path.display()
        ));
    }
    // Only this store's own folder: a record copied with the repository,
    // or written by hand, names another store's (or any) folder, which
    // would share its doorbell; the next waiter to arm records a new one.
    if folder.file_name() != Some(std::ffi::OsStr::new(&short_name(store))) {
        return Err(format!(
            "its record {} names a folder not made for this store",
            path.display()
        ));
    }
    Ok(Some(folder))
}

/// The runtime folders a short doorbell folder may go in, in order:
/// `$XDG_RUNTIME_DIR`, `$TMPDIR`, then `/tmp/mdkg-<owner>`, which is made
/// and checked as the doorbell folder is. Whether each is one to make.
#[cfg(unix)]
fn runtime_bases(owner: u32) -> Vec<(PathBuf, bool)> {
    #[cfg(test)]
    if let Some(bases) = BASES_OVERRIDE.with(|b| b.borrow().clone()) {
        return bases;
    }
    let mut bases = Vec::new();
    for name in ["XDG_RUNTIME_DIR", "TMPDIR"] {
        if let Some(v) = std::env::var_os(name).map(PathBuf::from)
            && v.is_absolute()
        {
            bases.push((v, false));
        }
    }
    bases.push((PathBuf::from(format!("/tmp/mdkg-{owner}")), true));
    bases
}

/// The short folder's name for the store at `store`: one per store
/// folder, from the hash of its canonical path.
#[cfg(unix)]
fn short_name(store: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let parent = store.parent().unwrap_or(Path::new("."));
    let canonical = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    format!("mdkg-wake-{:016x}", fnv1a(canonical.as_os_str().as_bytes()))
}

/// Makes `dir` 0700 if it isn't there, and checks it is a private folder
/// of `owner`.
#[cfg(unix)]
fn make_private(dir: &Path, owner: Option<u32>) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("can't make {}: {e}", dir.display())),
    }
    if !usable(dir, owner) {
        return Err(format!(
            "{} isn't a private folder of the store's owner",
            dir.display()
        ));
    }
    Ok(())
}

/// Writes the record naming `dir` beside the store: a new file (never
/// through a link), synced, then renamed over the old record. A record
/// lost to a crash is only made again by the next waiter.
#[cfg(unix)]
fn write_record(store: &Path, dir: &Path) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let record = record_path(store);
    let staged = record.with_file_name(format!(".{RECORD}.{}", fresh_name()));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&staged)?;
        file.write_all(dir.as_os_str().as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(&staged, &record)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    written
}

/// The folder a waiter binds in, made if need be: beside the store when
/// sockets fit there, else the short folder its record names, else a new
/// short folder, recorded. A wait that requires an existing folder makes none.
#[cfg(unix)]
fn make(store: &Path, existing_only: bool) -> Result<PathBuf, String> {
    let owner = store_owner(store);
    let no_create = if crate::store_writes_forbidden() {
        Some("--read-only")
    } else {
        existing_only.then_some("this wait")
    };
    let beside = folder(store);
    if fits(&beside) {
        if let Some(reason) = no_create {
            return check_private(&beside, owner, reason).map(|()| beside);
        }
        make_private(&beside, owner)?;
        return Ok(beside);
    }
    let too_long = too_long(&beside);
    let recorded = read_record(store, owner);
    if let Ok(Some(dir)) = &recorded {
        let ready = if let Some(reason) = no_create {
            check_private(dir, owner, reason)
        } else {
            make_private(dir, owner)
        };
        match ready {
            Ok(()) => return Ok(dir.clone()),
            Err(why) if no_create.is_some() => return Err(format!("{too_long}, and {why}")),
            // A recorded folder that can't be used is replaced below.
            Err(_) => {}
        }
    }
    if let Some(reason) = no_create {
        return Err(match recorded {
            Err(why) => format!("{too_long}, and {why}"),
            _ => format!("{too_long}, and {reason} records no short folder"),
        });
    }
    let Some(uid) = owner else {
        return Err(format!("{too_long}, and the store's folder can't be read"));
    };
    let name = short_name(store);
    let mut reasons = Vec::new();
    for (base, ours) in runtime_bases(uid) {
        let dir = base.join(&name);
        if !fits(&dir) {
            reasons.push(format!("{} is too deep", base.display()));
            continue;
        }
        let ready = if ours {
            make_private(&base, owner)
        } else if base.is_dir() {
            Ok(())
        } else {
            Err(format!("{} isn't a folder", base.display()))
        };
        match ready
            .and_then(|()| make_private(&dir, owner))
            .and_then(|()| can_bind(&dir))
        {
            Ok(()) => {}
            Err(why) => {
                reasons.push(why);
                continue;
            }
        }
        if let Err(e) = write_record(store, &dir) {
            return Err(format!(
                "{too_long}, and the record {} can't be written: {e}",
                record_path(store).display()
            ));
        }
        return Ok(dir);
    }
    Err(format!(
        "{too_long}, and no short folder could be used ({})",
        reasons.join("; ")
    ))
}

/// Whether a socket can be bound in `dir`: a folder that can be made but
/// not bound in (a sandbox's rule) is never recorded, so the next runtime
/// folder is tried. The probe's name is no socket name, so no ring or
/// sweep ever touches it, and it is removed at once.
#[cfg(unix)]
fn can_bind(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!("p{}", &fresh_name()[1..]));
    #[cfg(test)]
    if BIND_DENIED.with(|d| d.borrow().as_ref().is_some_and(|d| dir.starts_with(d))) {
        return Err(format!("can't bind a socket in {}: denied", dir.display()));
    }
    match UnixDatagram::bind(&probe) {
        Ok(socket) => {
            drop(socket);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!("can't bind a socket in {}: {e}", dir.display())),
    }
}

/// How many live waiters' sockets `dir` holds now: the ones that take a
/// connection (a dead one refuses it).
pub fn bound(dir: &Path) -> usize {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .take(MOST_SCANNED)
            .filter(|e| e.file_name().to_str().is_some_and(is_socket_name))
            .filter(|e| e.file_type().is_ok_and(|t| t.is_socket()))
            .filter(|e| UnixDatagram::unbound().is_ok_and(|probe| probe.connect(e.path()).is_ok()))
            .count()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        0
    }
}

/// Checks, making nothing, that `dir` is a private folder of `owner`.
#[cfg(unix)]
fn check_private(dir: &Path, owner: Option<u32>, reason: &str) -> Result<(), String> {
    if usable(dir, owner) {
        Ok(())
    } else if std::fs::symlink_metadata(dir).is_err() {
        Err(format!(
            "{reason} makes no doorbell folder, and {} isn't there yet",
            dir.display()
        ))
    } else {
        Err(format!(
            "{} isn't a private folder of the store's owner",
            dir.display()
        ))
    }
}

/// FNV-1a, 64 bits: the same in every build, unlike std's hasher.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn millis_env(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(default, |ms| Duration::from_millis(ms.max(10)))
}

/// How soon a polling waiter first looks, and again after each find.
pub fn fallback_poll() -> Duration {
    #[cfg(test)]
    if let Some((first, _)) = POLL_OVERRIDE.with(Cell::get) {
        return first;
    }
    millis_env(POLL_ENV, POLL_DEFAULT)
}

/// The longest gap a polling waiter backs off to: never less than the
/// first ([`fallback_poll`]).
pub fn longest_poll() -> Duration {
    #[cfg(test)]
    if let Some((first, most)) = POLL_OVERRIDE.with(Cell::get) {
        return most.max(first);
    }
    millis_env(POLL_MAX_ENV, POLL_MAX_DEFAULT).max(fallback_poll())
}

/// The gap after a polling look at `gap` that found nothing: twice it, up
/// to [`longest_poll`].
fn backed_off(gap: Duration) -> Duration {
    gap.saturating_mul(2).min(longest_poll())
}

/// Why a [`Waiter::wait`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Woke {
    /// A commit rang.
    Rung,
    /// The safety poll (when set) or, polling, the poll interval ran out.
    Safety,
    /// The caller's deadline passed.
    Deadline,
    /// The caller's stop predicate returned true.
    Stopped,
    /// The store file was replaced or removed since the waiter armed (seen
    /// at a ring or a safety poll): a connection opened before reads the old
    /// file, so the caller opens the store again.
    Stale,
}

/// What a waiter has to report, once each: callers turn these into their
/// diagnostics (`msg.wake_polling`, `msg.wake_missed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// The waiter polls the store instead of waiting on the doorbell; why.
    Polling(String),
    /// A look after the safety poll found what no ring announced, so some
    /// writer doesn't ring; the waiter polls for the rest of its wait.
    Missed,
}

impl Note {
    pub fn message(&self) -> String {
        match self {
            Self::Polling(why) => format!(
                "waiting by polling the store (every {} ms, backing off to {} ms while nothing \
                 comes): {why}",
                fallback_poll().as_millis(),
                longest_poll().as_millis()
            ),
            Self::Missed => format!(
                "new mail arrived without ringing the doorbell (a writer that doesn't ring: an \
                 older mdkg, or a sandbox that refuses the send); polling for the rest of this \
                 wait, every {} ms backing off to {} ms while nothing comes",
                fallback_poll().as_millis(),
                longest_poll().as_millis()
            ),
        }
    }
}

/// How a [`wait_for`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Waited<T> {
    /// The check found this.
    Found(T),
    /// The deadline passed, after a last look.
    Deadline,
    /// The stop predicate returned true.
    Stopped,
    /// The store was replaced ([`Woke::Stale`]): open it again, and wait
    /// again with the time left.
    Stale,
}

/// Waits on the store at `store` until `check` finds something, `deadline`
/// passes, or `stop` returns true: arms the doorbell, then checks, then
/// blocks, and checks again after each wake (and once more at the
/// deadline). `note` hears each [`Note`] once, as it happens. A check's
/// error ends the wait, unless the store file is no longer the one the
/// doorbell armed for: a check can fail on a store removed or replaced
/// under it, and that wait ends [`Waited::Stale`] instead, so its caller
/// opens the store again.
///
/// The check should be cheap when nothing changed: a wake can carry no news
/// (every commit to the store rings, mail or not).
pub fn wait_for<T, E>(
    store: &Path,
    deadline: impl Into<Option<Instant>>,
    safety_poll: Option<Duration>,
    stop: Option<&dyn Fn() -> bool>,
    note: &mut dyn FnMut(&Note),
    check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Waited<T>, E> {
    wait_for_mailbox(store, None, deadline, safety_poll, stop, note, check)
}

/// [`wait_for`] for a check that looks only for mail delivered to
/// `mailbox` (as [`Waiter::arm_for`]): commits that deliver only to other
/// mailboxes don't wake it.
pub fn wait_for_mailbox<T, E>(
    store: &Path,
    mailbox: Option<&str>,
    deadline: impl Into<Option<Instant>>,
    safety_poll: Option<Duration>,
    stop: Option<&dyn Fn() -> bool>,
    note: &mut dyn FnMut(&Note),
    check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Waited<T>, E> {
    let waiter = Waiter::arm_for(store, mailbox).with_safety_poll(safety_poll);
    wait_armed(waiter, deadline.into(), stop, false, None, note, check)
}

/// [`wait_for_mailbox`] for a caller whose every stop rings: whatever makes
/// `stop` true is persisted, or set, and then rings this doorbell ([`ring`])
/// or wakes the waiter. `stop` is then asked before each check, and every
/// 200 ms only while the waiter polls (it has no doorbell to ring), so an
/// idle wait wakes only for a ring, its safety look or `deadline`.
pub fn wait_for_mailbox_rung<T, E>(
    store: &Path,
    mailbox: Option<&str>,
    deadline: impl Into<Option<Instant>>,
    safety_poll: Option<Duration>,
    stop: &dyn Fn() -> bool,
    note: &mut dyn FnMut(&Note),
    check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Waited<T>, E> {
    Waiter::arm_for(store, mailbox)
        .with_safety_poll(safety_poll)
        .wait_for_rung(deadline, Some(stop), note, check)
}

/// The wait both share: `rung` asks `stop` after each wake rather than every 200 ms.
/// With `final_drain_used`, at most one deadline ring drain runs across reopens.
fn wait_armed<T, E>(
    mut waiter: Waiter,
    deadline: Option<Instant>,
    stop: Option<&dyn Fn() -> bool>,
    rung: bool,
    mut final_drain_used: Option<&mut bool>,
    note: &mut dyn FnMut(&Note),
    mut check: impl FnMut() -> Result<Option<T>, E>,
) -> Result<Waited<T>, E> {
    let stop_bell =
        (rung && stop.is_some() && waiter.cancel_read.is_none()).then(|| waiter.nudge());
    loop {
        for n in waiter.take_notes() {
            note(&n);
        }
        if rung && stop.is_some_and(|s| s()) {
            return Ok(Waited::Stopped);
        }
        let found = match check() {
            Ok(found) => found,
            Err(_) if waiter.replaced() => return Ok(Waited::Stale),
            Err(e) => return Err(e),
        };
        if let Some(found) = found {
            waiter.found();
            for n in waiter.take_notes() {
                note(&n);
            }
            return Ok(Waited::Found(found));
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            if let Some(used) = final_drain_used.as_deref_mut()
                && !*used
            {
                *used = true;
                match waiter.drain_at_deadline() {
                    Woke::Rung => continue,
                    Woke::Stale => return Ok(Waited::Stale),
                    Woke::Deadline | Woke::Safety | Woke::Stopped => return Ok(Waited::Deadline),
                }
            }
            return Ok(Waited::Deadline);
        }
        // The private pipe works across any bell replacement. A named
        // nudge can reach only the original bell.
        let stop_rings = waiter.cancel_read.is_some()
            || !waiter.polls()
                && stop_bell
                    .as_ref()
                    .is_some_and(|bell| bell.path() == waiter.bell_path());
        let asked = if stop_rings { None } else { stop };
        match waiter.wait_bounded(deadline, asked, final_drain_used.as_deref_mut()) {
            Woke::Rung | Woke::Safety | Woke::Deadline => {}
            Woke::Stopped => return Ok(Waited::Stopped),
            Woke::Stale => return Ok(Waited::Stale),
        }
    }
}

/// One waiter's doorbell: its socket, removed when it's dropped. Prefer
/// [`wait_for`]; a caller with a loop of its own (one that never ends on a
/// find, as `msg watch`) arms one, checks, calls [`Waiter::found`] when a
/// check finds something new, and reports [`Waiter::take_notes`].
///
/// One thread owns a waiter: `wait` takes `&mut self`, and it is not `Sync`.
pub struct Waiter {
    bell: Result<Bell, Unarmed>,
    cancel_read: Option<std::io::PipeReader>,
    /// The store armed for, when known: re-arming and [`Woke::Stale`] need it.
    store: Option<PathBuf>,
    /// The hash of the mailbox armed for; `None` for a watcher.
    key: Option<u32>,
    /// The store file's device and inode at arming, once it exists.
    file: Option<(u64, u64)>,
    /// Initial arming and rebinding must use a folder that already exists.
    existing_only: bool,
    /// The last wait ended on the safety poll.
    after_safety: bool,
    /// A writer didn't ring, or the socket keeps failing: poll from here on.
    deaf: bool,
    /// Why it went deaf, for [`health`].
    deaf_why: Option<String>,
    /// Its socket keeps failing: it sleeps instead of blocking on it. A
    /// waiter deaf only to a writer that doesn't ring still wakes on rings.
    broken: bool,
    /// A polling waiter's gap to its next look: it backs off while it
    /// finds nothing ([`backed_off`]).
    gap: Duration,
    /// Optional explicit backoff ceiling for internal non-mailbox waiters
    /// (independent of `MDKG_WAIT_POLL_MS` / `MDKG_WAIT_POLL_MAX_MS`).
    max_gap: Option<Duration>,
    /// Receive errors in a row.
    failures: u32,
    /// The deadline the latest wait was for, and when the first wait for
    /// it began: how long a wait toward it lasts, for [`health`].
    toward: Option<(Instant, Instant)>,
    /// When the safety poll runs out: set by the first wait after a look.
    next_safety: Option<Instant>,
    /// The caller's interval for safety looks while the doorbell is armed.
    safety_poll: Option<Duration>,
    /// Whether its waits count in [`health`] (see [`Waiter::uncounted`]).
    counted: bool,
    notes: Vec<Note>,
    _one_thread: PhantomData<Cell<()>>,
}

struct Unarmed(String);

/// A one-shot wake for call cancellation. Closing the writer makes the
/// private reader ready even if the store's named socket has disappeared.
#[derive(Debug)]
pub struct CancelWake(Option<std::io::PipeWriter>);

impl CancelWake {
    /// Wakes the waiter. The caller sets its cancel flag first.
    pub fn cancel(&mut self) {
        drop(self.0.take());
    }
}

/// Wakes one [`Waiter`] from another thread, at once: a byte to that
/// waiter's own socket, as a ring sends, and to no other. For a caller
/// that stops a wait from outside it, after setting what its stop
/// predicate reads; the wait then returns [`Woke::Rung`] or
/// [`Woke::Stopped`]. A waiter with no socket (one that polls), or one
/// that bound a new socket since, isn't reached: it asks its stop
/// predicate within 200 ms anyway.
#[derive(Debug, Clone)]
pub struct Nudge(Option<PathBuf>);

impl Nudge {
    /// Sends the byte. Never fails and never blocks: a full queue already
    /// holds a wake.
    pub fn send(&self) {
        #[cfg(unix)]
        if let Some(path) = &self.0
            && let Ok(sender) = UnixDatagram::unbound()
            && sender.set_nonblocking(true).is_ok()
        {
            let _ = sender.send_to(&[1], path);
        }
    }

    /// The waiter's socket, for a signal handler that sends its byte
    /// (`signal_hook::low_level::pipe` on a datagram socket connected to
    /// it); `None` for a waiter that polls.
    pub fn path(&self) -> Option<&Path> {
        self.0.as_deref()
    }
}

struct Bell {
    #[cfg(unix)]
    socket: UnixDatagram,
    path: PathBuf,
}

impl Drop for Bell {
    fn drop(&mut self) {
        #[cfg(unix)]
        remove_socket(&self.path);
    }
}

impl std::fmt::Debug for Waiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.bell {
            Ok(bell) => f
                .debug_struct("Waiter")
                .field("socket", &bell.path)
                .finish(),
            Err(Unarmed(why)) => f.debug_struct("Waiter").field("unarmed", why).finish(),
        }
    }
}

/// A socket name this module makes: `w` and 16 hex digits. Only these are
/// ever removed by a ring or a sweep.
fn is_socket_name(name: &str) -> bool {
    name.len() == NAME_LEN
        && name.starts_with('w')
        && name[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The mailbox hash a mail waiter's socket name carries; `None` for a
/// watcher's (all lowercase: never an `A`).
fn key_of(name: &str) -> Option<u32> {
    if !is_socket_name(name) || name.as_bytes()[1] != b'A' {
        return None;
    }
    u32::from_str_radix(&name[2..9], 16).ok()
}

/// The hash of `mailbox` that names its waiters' sockets.
fn mailbox_key(mailbox: &str) -> u32 {
    (fnv1a(mailbox.as_bytes()) & KEY_MASK) as u32
}

/// A new socket name: a watcher's, or a mail waiter's for `key`.
fn socket_name(key: Option<u32>) -> String {
    let fresh = fresh_name();
    match key {
        None => fresh,
        Some(key) => {
            let own = u32::from_str_radix(&fresh[9..], 16).unwrap_or(0);
            format!("wA{key:07X}{own:08X}")
        }
    }
}

/// A new watcher's socket name: unique to this process, call and moment.
fn fresh_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut seed = Vec::with_capacity(32);
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&NEXT.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    seed.extend_from_slice(&nanos.to_le_bytes());
    format!("w{:016x}", fnv1a(&seed))
}

/// The device and inode of the file at `path`, if there is one.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

impl Waiter {
    /// Arms a waiter for the store at `store`: from here on, every commit
    /// to it by a connection of this library rings it. Arm before the
    /// first check of the store. Never fails, and never opens or creates
    /// the store: a waiter that can't arm polls, with a [`Note::Polling`].
    pub fn arm(store: &Path) -> Self {
        Self::arm_for(store, None)
    }

    /// [`Waiter::arm`] for a waiter that looks only for mail delivered to
    /// `mailbox` (its own, or one it reads): a commit that delivers only
    /// to other mailboxes doesn't ring it. `None` arms a watcher, which
    /// every commit rings. A waiter that also reads roles' mailboxes arms
    /// for its own: a delivery to a role rings its holders' waiters.
    pub fn arm_for(store: &Path, mailbox: Option<&str>) -> Self {
        Self::arm_for_with_policy(store, mailbox, false)
    }

    /// Arms like [`Waiter::arm_for`], using only an existing doorbell folder.
    /// Initial arming and rebinding both fall back to polling if it is missing.
    pub fn arm_for_existing(store: &Path, mailbox: Option<&str>) -> Self {
        Self::arm_for_with_policy(store, mailbox, true)
    }

    fn arm_for_with_policy(store: &Path, mailbox: Option<&str>, existing_only: bool) -> Self {
        let key = mailbox.map(mailbox_key);
        let mut waiter = Self::new(
            Bell::bind(store, key, existing_only),
            Some(store.to_path_buf()),
        );
        waiter.key = key;
        waiter.file = file_id(store);
        waiter.existing_only = existing_only;
        waiter
    }

    /// A waiter that polls, for a caller that has no store path to arm.
    pub fn polling(reason: impl Into<String>) -> Self {
        Self::new(Err(Unarmed(reason.into())), None)
    }

    fn new(bell: Result<Bell, Unarmed>, store: Option<PathBuf>) -> Self {
        let notes = match &bell {
            Err(Unarmed(why)) => vec![Note::Polling(why.clone())],
            Ok(_) => Vec::new(),
        };
        Self {
            bell,
            cancel_read: None,
            store,
            key: None,
            file: None,
            existing_only: false,
            after_safety: false,
            deaf: false,
            deaf_why: None,
            broken: false,
            gap: fallback_poll(),
            max_gap: None,
            toward: None,
            failures: 0,
            next_safety: None,
            safety_poll: None,
            counted: true,
            notes,
            _one_thread: PhantomData,
        }
    }

    /// Enables safety looks on an armed doorbell at the given interval.
    /// `None` or zero disables them. Fallback polling has its own cadence.
    pub fn with_safety_poll(mut self, interval: Option<Duration>) -> Self {
        self.safety_poll = interval.filter(|d| !d.is_zero());
        self.next_safety = None;
        self
    }

    /// This waiter's waits leave [`health`] alone: for a process's own
    /// housekeeping waiter (a supervisor's counts writer), so the counts
    /// it writes describe the process's mail waits, not itself.
    pub fn uncounted(mut self) -> Self {
        self.counted = false;
        self
    }

    /// Sets explicit initial and maximum fallback poll intervals for an
    /// internal polling waiter, independent of mailbox polling settings.
    pub fn with_poll_bounds(mut self, first: Duration, max: Duration) -> Self {
        self.gap = first;
        self.max_gap = Some(max.max(first));
        self
    }

    /// What wakes this waiter from another thread at once ([`Nudge`]).
    pub fn nudge(&self) -> Nudge {
        Nudge(self.bell_path().map(Path::to_path_buf))
    }

    fn bell_path(&self) -> Option<&Path> {
        self.bell.as_ref().ok().map(|bell| bell.path.as_path())
    }

    /// Arms a call's private cancel wake once, before it waits. Keep the
    /// returned handle until the wait ends. If it cannot be armed, the
    /// waiter uses its existing bounded stop checks.
    pub fn cancel_waker(&mut self) -> Option<CancelWake> {
        #[cfg(unix)]
        match std::io::pipe() {
            Ok((reader, writer)) => {
                self.cancel_read = Some(reader);
                Some(CancelWake(Some(writer)))
            }
            Err(error) => {
                self.poll_instead(format!("can't arm the cancel pipe: {error}"));
                None
            }
        }
        #[cfg(not(unix))]
        None
    }

    /// Runs a check on an already armed waiter. When `stop` is supplied,
    /// the caller must wake the waiter as it sets the flag. Without a
    /// usable wake, the waiter checks the flag every 200 ms.
    pub fn wait_for_rung<T, E>(
        self,
        deadline: impl Into<Option<Instant>>,
        stop: Option<&dyn Fn() -> bool>,
        note: &mut dyn FnMut(&Note),
        check: impl FnMut() -> Result<Option<T>, E>,
    ) -> Result<Waited<T>, E> {
        wait_armed(self, deadline.into(), stop, true, None, note, check)
    }

    /// Like [`Waiter::wait_for_rung`], with a shared one-shot deadline drain budget.
    pub fn wait_for_rung_bounded<T, E>(
        self,
        deadline: impl Into<Option<Instant>>,
        stop: Option<&dyn Fn() -> bool>,
        final_drain_used: Option<&mut bool>,
        note: &mut dyn FnMut(&Note),
        check: impl FnMut() -> Result<Option<T>, E>,
    ) -> Result<Waited<T>, E> {
        wait_armed(
            self,
            deadline.into(),
            stop,
            true,
            final_drain_used,
            note,
            check,
        )
    }

    /// Non-blockingly drains a queued ring at deadline using normal wake accounting.
    fn drain_at_deadline(&mut self) -> Woke {
        let drained = matches!(&self.bell, Ok(bell) if !self.broken && bell.drain());
        if !drained {
            return Woke::Deadline;
        }
        self.after_safety = false;
        self.next_safety = None;
        self.report(Woke::Rung, self.period());
        if self.replaced_at_ring() {
            Woke::Stale
        } else {
            Woke::Rung
        }
    }

    /// Whether this waiter polls instead of waiting on the doorbell.
    pub fn polls(&self) -> bool {
        self.bell.is_err() || self.deaf
    }

    /// What there is to report since the last call: each note once.
    pub fn take_notes(&mut self) -> Vec<Note> {
        std::mem::take(&mut self.notes)
    }

    /// The caller's check after the last wait found something new. After a
    /// safety poll that means a writer didn't ring: the waiter notes it
    /// ([`Note::Missed`]) and polls from here on.
    pub fn found(&mut self) {
        // A find is activity: a polling waiter looks soon again.
        self.gap = fallback_poll();
        if self.after_safety && self.bell.is_ok() && !self.deaf {
            self.deaf = true;
            self.deaf_why = Some("a writer didn't ring".into());
            self.next_safety = None;
            self.notes.push(Note::Missed);
        }
        self.after_safety = false;
    }

    /// Blocks until a ring, the safety poll (when set, or while it polls),
    /// `until` (None waits indefinitely), the cancel pipe closing, or `stop` returning true. With
    /// `stop`, it is asked at least every 200 ms. Rings queued during
    /// the caller's check end the block at once; those queued by the time it
    /// ends are drained, so one wake answers them all. A ring after the
    /// store file was replaced is [`Woke::Stale`]: a restore rings.
    pub fn wait(
        &mut self,
        until: impl Into<Option<Instant>>,
        stop: Option<&dyn Fn() -> bool>,
    ) -> Woke {
        self.wait_bounded(until.into(), stop, None)
    }

    fn wait_bounded(
        &mut self,
        until: Option<Instant>,
        stop: Option<&dyn Fn() -> bool>,
        final_drain_used: Option<&mut bool>,
    ) -> Woke {
        let polled = self.polls();
        if self.toward.map(|(to, _)| to) != until {
            self.toward = until.map(|to| (to, Instant::now()));
        }
        let period = self.period();
        // What the latest wait is, from when it starts: a wait with no
        // timer may block for as long as nothing happens.
        self.note_latest(period);
        let mut woke = self.block_until(until, stop, final_drain_used);
        if matches!(woke, Woke::Rung | Woke::Safety | Woke::Stale) {
            // The caller looks now: the safety poll counts from here.
            self.next_safety = None;
        }
        if polled && woke == Woke::Safety {
            // Unless this look finds something ([`Waiter::found`]), the
            // next comes later.
            self.gap = match self.max_gap {
                Some(max) => self.gap.saturating_mul(2).min(max),
                None => backed_off(self.gap),
            };
        }
        self.report(woke, period);
        if woke == Woke::Rung && self.replaced_at_ring() {
            woke = Woke::Stale;
        }
        woke
    }

    /// How long a block waits at most for a ring: the safety poll when the
    /// machine sets one, or while it polls, its gap to the next look.
    /// `None`: only a ring, a stop or the caller's deadline ends it.
    fn period(&self) -> Option<Duration> {
        if self.polls() {
            Some(self.gap)
        } else {
            self.safety_poll
        }
    }

    /// Whether the store file is another than the one armed for, looked at
    /// after a ring (one `stat`): a restore puts a new file in place and
    /// rings, and with no safety poll this ring is when a waiter sees it.
    /// A store that didn't exist at arming is noted now.
    fn replaced_at_ring(&mut self) -> bool {
        if self.file.is_none() {
            if let Some(store) = &self.store {
                self.file = file_id(store);
            }
            return false;
        }
        self.replaced()
    }

    /// Counts how this wait ended, and records again whether this waiter
    /// polls and why, for [`health`].
    fn report(&self, woke: Woke, period: Option<Duration>) {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.counted {
            return;
        }
        match woke {
            Woke::Rung => WAITS_RUNG.fetch_add(1, Relaxed),
            Woke::Safety | Woke::Stale => SAFETY_POLLS.fetch_add(1, Relaxed),
            Woke::Deadline => DEADLINES.fetch_add(1, Relaxed),
            Woke::Stopped => 0,
        };
        self.note_latest(period);
    }

    /// Records whether this waiter polls and why, its longest block and
    /// its span toward the deadline, as the latest wait's, for [`health`].
    fn note_latest(&self, period: Option<Duration>) {
        if !self.counted {
            return;
        }
        let span = self
            .toward
            .map(|(until, began)| millis(until.saturating_duration_since(began)));
        let polls = self.polls();
        let why = match &self.bell {
            _ if !polls => None,
            Err(Unarmed(why)) => Some(why.clone()),
            Ok(_) => self.deaf_why.clone(),
        };
        if let Ok(mut latest) = LATEST_WAIT.lock() {
            *latest = Some(LatestWait {
                polls,
                why,
                period_ms: period.map(millis),
                span_ms: span,
            });
        }
    }

    fn block_until(
        &mut self,
        until: Option<Instant>,
        stop: Option<&dyn Fn() -> bool>,
        mut final_drain_used: Option<&mut bool>,
    ) -> Woke {
        self.after_safety = false;
        // Counted from the last look, not from this call: a caller whose
        // own deadlines come sooner (a heartbeat) still gets its safety poll.
        let limit = match (self.next_safety, self.period()) {
            (Some(at), _) => Some(at),
            (None, Some(period)) => {
                let at = Instant::now() + period;
                self.next_safety = Some(at);
                Some(at)
            }
            (None, None) => None,
        };
        loop {
            if stop.is_some_and(|s| s()) {
                return Woke::Stopped;
            }
            let now = Instant::now();
            // Bounded waits check caller expiry before safety() and charge `used` first.
            if let Some(used) = final_drain_used.as_deref_mut()
                && until.is_some_and(|until| now >= until)
            {
                if !std::mem::replace(used, true)
                    && let Ok(bell) = &self.bell
                    && !self.broken
                    && bell.drain()
                {
                    return Woke::Rung;
                }
                return Woke::Deadline;
            }
            // The safety poll and a queued ring come before the caller's
            // deadline. A caller whose deadline is always already past by the
            // time it waits again (a git read slower than its interval, on a
            // loaded machine) would otherwise never look at the store.
            if limit.is_some_and(|limit| now >= limit) {
                return self.safety();
            }
            if until.is_some_and(|until| now >= until) {
                if let Ok(bell) = &self.bell
                    && !self.broken
                    && bell.drain()
                {
                    return Woke::Rung;
                }
                return Woke::Deadline;
            }
            let mut slice = limit.into_iter().chain(until).min().map(|at| at - now);
            // Ending this block only to ask the stop is a wake of its own,
            // counted for [`health`].
            let looks_at_stop = stop.is_some() && slice.is_none_or(|span| STOP_SLICE < span);
            if looks_at_stop {
                slice = Some(STOP_SLICE);
            }
            let looks_at_stop = looks_at_stop && self.counted;
            #[cfg(unix)]
            if let Some(cancel) = &self.cancel_read {
                let bell = self.bell.as_ref().ok().filter(|_| !self.broken);
                match block_with_cancel(cancel, bell, slice) {
                    Ok(Some(woke)) => return woke,
                    Ok(None) if looks_at_stop => count_stop_look(),
                    Ok(None) | Err(rustix::io::Errno::INTR) => {}
                    Err(error) => {
                        self.cancel_read = None;
                        self.poll_instead(format!("can't wait on the cancel pipe: {error}"));
                        return Woke::Safety;
                    }
                }
                continue;
            }
            match &self.bell {
                Ok(_) if self.broken => {
                    sleep_slice(slice.expect("fallback has a poll interval"), looks_at_stop)
                }
                Ok(bell) => match bell.block(slice) {
                    Ok(true) => {
                        self.failures = 0;
                        bell.drain();
                        return Woke::Rung;
                    }
                    Ok(false) => {
                        self.failures = 0;
                        if looks_at_stop {
                            count_stop_look();
                        }
                    }
                    Err(e) => {
                        self.failures += 1;
                        if self.failures >= MOST_FAILURES {
                            self.broken = true;
                            self.poll_instead(format!("the doorbell's socket keeps failing: {e}"));
                            return Woke::Safety;
                        }
                    }
                },
                Err(_) => sleep_slice(slice.expect("fallback has a poll interval"), looks_at_stop),
            }
        }
    }

    fn poll_instead(&mut self, why: String) {
        self.deaf = true;
        self.deaf_why = Some(why.clone());
        self.next_safety = None;
        self.notes.push(Note::Polling(why));
    }

    /// Whether the store file is no longer the one armed for: removed, or
    /// another file in its place. Seen once, as at the safety poll.
    fn replaced(&mut self) -> bool {
        let (Some(store), Some(was)) = (&self.store, self.file) else {
            return false;
        };
        let now = file_id(store);
        if now == Some(was) {
            return false;
        }
        self.file = now;
        true
    }

    /// At the safety poll: a ring that came just now still counts as one;
    /// a socket someone removed is bound again; a replaced store is
    /// [`Woke::Stale`].
    fn safety(&mut self) -> Woke {
        if let Ok(bell) = &self.bell
            && bell.drain()
        {
            return Woke::Rung;
        }
        let Some(store) = self.store.clone() else {
            self.after_safety = true;
            return Woke::Safety;
        };
        if let Ok(bell) = &self.bell
            && (!bell.present() || bell.moved(&store))
        {
            // Drop the old bell first: its name may be bound again.
            self.bell = Err(Unarmed(String::new()));
            self.bell = Bell::bind(&store, self.key, self.existing_only);
            if let Err(Unarmed(why)) = &self.bell {
                self.notes.push(Note::Polling(why.clone()));
            }
        }
        let now = file_id(&store);
        match self.file {
            None => self.file = now,
            Some(was) if now != Some(was) => {
                self.file = now;
                return Woke::Stale;
            }
            Some(_) => {}
        }
        self.after_safety = true;
        Woke::Safety
    }
}

/// Waits on the same slice as the doorbell receive. Without a named bell
/// this is the existing fallback interval, interruptible by cancellation.
#[cfg(unix)]
fn block_with_cancel(
    cancel: &std::io::PipeReader,
    bell: Option<&Bell>,
    slice: Option<Duration>,
) -> rustix::io::Result<Option<Woke>> {
    use rustix::event::{PollFd, PollFlags, poll};

    // The first descriptor always watches cancellation. The second is
    // used only when there's a store doorbell to watch.
    let mut fds = [
        PollFd::new(cancel, PollFlags::IN),
        PollFd::new(cancel, PollFlags::IN),
    ];
    let count = if let Some(bell) = bell {
        fds[1] = PollFd::new(&bell.socket, PollFlags::IN);
        2
    } else {
        1
    };
    let timeout = poll_timeout(slice);
    if poll(&mut fds[..count], timeout.as_ref())? == 0 {
        return Ok(None);
    }
    if fds[0].revents().contains(PollFlags::HUP) {
        return Ok(Some(Woke::Stopped));
    }
    if let Some(bell) = bell
        && fds[1].revents().contains(PollFlags::IN)
    {
        bell.drain();
        return Ok(Some(Woke::Rung));
    }
    Err(rustix::io::Errno::IO)
}

#[cfg(unix)]
fn poll_timeout(slice: Option<Duration>) -> Option<rustix::event::Timespec> {
    slice
        .map(|span| rustix::event::Timespec::try_from(span.min(MOST_BLOCK)).expect("at most a day"))
}

impl Bell {
    #[cfg(unix)]
    fn bind(store: &Path, key: Option<u32>, existing_only: bool) -> Result<Self, Unarmed> {
        if std::env::var(MODE_ENV).is_ok_and(|v| v == "poll") {
            return Err(Unarmed(format!("{MODE_ENV}=poll")));
        }
        // Beside the store, or the short folder when that is too deep.
        let dir = make(store, existing_only).map_err(Unarmed)?;
        sweep(&dir);
        // A live waiter may hold a name that comes up again: never take it
        // over, choose another.
        let mut tries = 0;
        let (socket, path) = loop {
            let path = dir.join(socket_name(key));
            match UnixDatagram::bind(&path) {
                Ok(socket) => break (socket, path),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tries < 4 => tries += 1,
                Err(e) => {
                    return Err(Unarmed(format!(
                        "can't bind a socket at {} ({} bytes): {e}",
                        path.display(),
                        path.as_os_str().len()
                    )));
                }
            }
        };
        Ok(Self { socket, path })
    }

    #[cfg(not(unix))]
    fn bind(_store: &Path, _key: Option<u32>, _existing_only: bool) -> Result<Self, Unarmed> {
        Err(Unarmed("the doorbell needs Unix sockets".into()))
    }

    /// Whether the store's doorbell is now another folder than this bell's
    /// (its record names a new short folder): a ring no longer reaches it.
    fn moved(&self, store: &Path) -> bool {
        #[cfg(unix)]
        {
            find(store).is_ok_and(|p| p.folder() != self.path.parent())
        }
        #[cfg(not(unix))]
        {
            let _ = store;
            false
        }
    }

    /// Whether this bell's socket file is still there.
    fn present(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_socket())
        }
        #[cfg(not(unix))]
        false
    }

    /// Waits up to `slice` for a byte: whether one came, or the socket's
    /// error (after the slice has passed, so a broken socket never spins).
    #[cfg(unix)]
    fn block(&self, slice: Option<Duration>) -> std::io::Result<bool> {
        // A receive timeout past a day is refused on some systems (EDOM on
        // macOS): a longer block is several, which wakes nothing anyone sees.
        let slice = slice.map(|span| span.clamp(Duration::from_millis(1), MOST_BLOCK));
        let started = Instant::now();
        let mut byte = [0u8; 16];
        let got = self
            .socket
            .set_read_timeout(slice)
            .and_then(|()| self.socket.recv(&mut byte));
        match got {
            Ok(_) => Ok(true),
            Err(e) => {
                use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
                if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) {
                    return Ok(false);
                }
                std::thread::sleep(
                    slice
                        .unwrap_or(STOP_SLICE)
                        .saturating_sub(started.elapsed()),
                );
                Err(e)
            }
        }
    }

    #[cfg(not(unix))]
    fn block(&self, slice: Option<Duration>) -> std::io::Result<bool> {
        std::thread::sleep(slice.expect("fallback has a poll interval"));
        Ok(false)
    }

    /// Takes the bytes already queued, up to [`MOST_DRAINED`]: true when
    /// there was one. Any left end the next block at once, for one more look.
    fn drain(&self) -> bool {
        self.drain_up_to(MOST_DRAINED) > 0
    }

    /// Takes at most `most` queued rings, and says how many it took.
    #[cfg(unix)]
    fn drain_up_to(&self, most: usize) -> usize {
        let mut taken = 0;
        if self.socket.set_nonblocking(true).is_ok() {
            let mut byte = [0u8; 16];
            while taken < most && self.socket.recv(&mut byte).is_ok() {
                taken += 1;
            }
            let _ = self.socket.set_nonblocking(false);
        }
        taken
    }

    #[cfg(not(unix))]
    fn drain_up_to(&self, _most: usize) -> usize {
        0
    }
}

/// Removes the sockets in `dir` whose waiter is gone, found by a connect
/// that is refused (which sends nothing, so no live waiter wakes).
#[cfg(unix)]
fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten().take(MOST_SCANNED) {
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_socket_name) {
            continue;
        }
        let path = entry.path();
        let Ok(probe) = UnixDatagram::unbound() else {
            return;
        };
        if probe
            .connect(&path)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
        {
            remove_dead_socket(&path);
        }
    }
}

/// Which waiters a commit rings.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rung {
    /// Every waiter: a commit no code attributed, or one that may show
    /// mail without a delivery a mail waiter's key names.
    All,
    /// The watchers, and the mail waiters of these mailboxes (none: the
    /// watchers only).
    Mailboxes(BTreeSet<String>),
}

/// What commits have rung, in this process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RingStats {
    /// Commits (and [`ring`] calls) that rang.
    pub commits: u64,
    /// Of those, the ones that rang every waiter.
    pub broadcasts: u64,
    /// Sockets rung, in all.
    pub rung: u64,
    /// Sockets the last commit rang.
    pub last_rung: u64,
    /// Failed sends and sender setup failures, including permission denials.
    pub failed: u64,
    /// Permission denials (EACCES or EPERM), a subset of failed.
    pub denied: u64,
}

static FAILED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DENIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COMMITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static BROADCASTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RUNG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_RUNG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// Sockets the last commit (or [`ring`]) on this thread rang.
    static LAST_HERE: Cell<Option<u64>> = const { Cell::new(None) };
}

/// How many sockets the last commit (or [`ring`]) on this thread rang:
/// `None` before the first.
pub fn last_rung_here() -> Option<u64> {
    LAST_HERE.with(Cell::get)
}

/// How this process's waits were woken, since it began.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Health {
    /// Waits a ring ended ([`Woke::Rung`]).
    pub rings: u64,
    /// Waits the safety poll ended ([`Woke::Safety`], or [`Woke::Stale`]
    /// seen there); a polling waiter's every look. 0 on a machine with no
    /// safety poll whose waiters don't poll.
    pub safety_polls: u64,
    /// Whether the latest wait's waiter polls instead of waiting on the
    /// doorbell; `None` before any wait.
    pub polls: Option<bool>,
    /// Why it polls (the reason its [`Note::Polling`] gave, or "a writer
    /// didn't ring" after [`Note::Missed`]); `None` when it doesn't.
    pub reason: Option<String>,
    /// Waits the caller's deadline ended ([`Woke::Deadline`]).
    pub deadlines: u64,
    /// Blocks ended only to ask the caller's stop, every 200 ms: a waiter
    /// with no doorbell to ring, or a caller whose stop doesn't ring it.
    pub stop_looks: u64,
    /// The latest wait's longest block, in ms: the safety poll when the
    /// machine sets one, or the gap to its next look while it polls. `None`
    /// before any wait, and while an idle block has no timer.
    pub period_ms: Option<u64>,
    /// How long the latest wait's caller waits toward its deadline, in ms,
    /// from its first wait for it. `None` before any wait.
    pub span_ms: Option<u64>,
}

/// How often a block asks a stop predicate, in ms ([`Health::stop_looks`]).
pub const STOP_LOOK_MS: u64 = 200;
const _: () = assert!(STOP_SLICE.as_millis() == STOP_LOOK_MS as u128);

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn count_stop_look() {
    STOP_LOOKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Sleeps out a slice, counting it as a stop look when that's all it was for.
fn sleep_slice(slice: Duration, looks_at_stop: bool) {
    std::thread::sleep(slice);
    if looks_at_stop {
        count_stop_look();
    }
}

static WAITS_RUNG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SAFETY_POLLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DEADLINES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static STOP_LOOKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone)]
struct LatestWait {
    polls: bool,
    why: Option<String>,
    period_ms: Option<u64>,
    span_ms: Option<u64>,
}
static LATEST_WAIT: std::sync::Mutex<Option<LatestWait>> = std::sync::Mutex::new(None);

/// How this process's waits were woken so far: the waiting side of wake
/// health, as [`stats`] is the ringing side. Reads nothing from the store.
pub fn health() -> Health {
    use std::sync::atomic::Ordering::Relaxed;
    let latest = LATEST_WAIT.lock().ok().and_then(|l| l.clone());
    Health {
        rings: WAITS_RUNG.load(Relaxed),
        safety_polls: SAFETY_POLLS.load(Relaxed),
        polls: latest.as_ref().map(|l| l.polls),
        reason: latest.as_ref().and_then(|l| l.why.clone()),
        deadlines: DEADLINES.load(Relaxed),
        stop_looks: STOP_LOOKS.load(Relaxed),
        period_ms: latest.as_ref().and_then(|l| l.period_ms),
        span_ms: latest.and_then(|l| l.span_ms),
    }
}

/// What this process's commits have rung so far: the wake-health counters.
pub fn stats() -> RingStats {
    use std::sync::atomic::Ordering::Relaxed;
    RingStats {
        failed: FAILED.load(Relaxed),
        denied: DENIED.load(Relaxed),
        commits: COMMITS.load(Relaxed),
        broadcasts: BROADCASTS.load(Relaxed),
        rung: RUNG.load(Relaxed),
        last_rung: LAST_RUNG.load(Relaxed),
    }
}

fn count(rung: &Rung, sockets: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let sockets = sockets as u64;
    COMMITS.fetch_add(1, Relaxed);
    if *rung == Rung::All {
        BROADCASTS.fetch_add(1, Relaxed);
    }
    RUNG.fetch_add(sockets, Relaxed);
    LAST_RUNG.store(sockets, Relaxed);
    LAST_HERE.with(|l| l.set(Some(sockets)));
}

/// Rings every waiter of the store at `store`, and returns how many it
/// rang. The store's own connections ring after each commit; call this
/// only for a write made some other way. Never fails and never blocks: a
/// socket whose waiter is gone is removed, and a full queue already holds
/// a ring.
pub fn ring(store: &Path) -> usize {
    ring_to(store, &Rung::All)
}

/// Ring all keyed and unkeyed waiters after a sandboxed turn exits.
pub use ring as ring_all;

/// Rings the waiters of the store at `store` armed for one of `mailboxes`,
/// and the watchers, and returns how many it rang. A waiter armed for one
/// of them is never left out for a waiter of another mailbox: for a write
/// a known set of waiters must see at once, such as a stop addressed to an
/// agent. Never fails and never blocks, as [`ring`].
pub fn ring_mailboxes<S: AsRef<str>>(
    store: &Path,
    mailboxes: impl IntoIterator<Item = S>,
) -> usize {
    let boxes = mailboxes
        .into_iter()
        .map(|m| m.as_ref().to_owned())
        .collect();
    ring_to(store, &Rung::Mailboxes(boxes))
}

/// Rings the watchers of the store at `store` only, never a mail waiter,
/// and isn't counted as a commit in [`stats`]: a writable connection's
/// close that left the store idle, so a watch whose look met the
/// closer's lock looks again. Never fails and never blocks, as [`ring`].
pub fn ring_watchers_closed(store: &Path) -> usize {
    send_rings(store, &Rung::Mailboxes(BTreeSet::new()))
}

/// Rings the waiters of the store at `store` that `rung` names; how many.
fn ring_to(store: &Path, rung: &Rung) -> usize {
    let sent = send_rings(store, rung);
    count(rung, sent);
    sent
}

thread_local! {
    static SEND_FAILURES: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// Counts on this writer thread (denied, other), for a host reporting
/// one call. Reading the counters neither writes the store nor rings it.
pub fn ring_failures_here() -> (u64, u64) {
    SEND_FAILURES.get()
}

#[cfg(unix)]
fn ring_failed(error: &std::io::Error) {
    use std::sync::atomic::Ordering::Relaxed;
    FAILED.fetch_add(1, Relaxed);
    let (denied, other) = SEND_FAILURES.get();
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        DENIED.fetch_add(1, Relaxed);
        SEND_FAILURES.set((denied + 1, other));
    } else {
        SEND_FAILURES.set((denied, other + 1));
    }
}

#[cfg(all(test, unix))]
thread_local! {
    // Simulate the sandbox's denial at the send syscall, even in root-run tests.
    static SEND_ERROR: Cell<Option<rustix::io::Errno>> = const { Cell::new(None) };
}

#[cfg(unix)]
fn send_ring(sender: &UnixDatagram, path: &Path) -> std::io::Result<usize> {
    #[cfg(test)]
    if let Some(error) = SEND_ERROR.take() {
        return Err(error.into());
    }
    sender.send_to(&[1], path)
}

fn send_rings(store: &Path, rung: &Rung) -> usize {
    #[cfg(unix)]
    {
        // Beside the store, or the short folder its record names.
        let Some(dir) = find(store)
            .ok()
            .and_then(|p| p.folder().map(Path::to_path_buf))
        else {
            return 0;
        };
        // Never through a link or into a folder others may write.
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if private(&meta, store_owner(store)) => {}
            Ok(_) => return 0,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
            Err(e) => {
                ring_failed(&e);
                return 0;
            }
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                ring_failed(&error);
                return 0;
            }
        };
        let keys: Option<BTreeSet<u32>> = match rung {
            Rung::All => None,
            Rung::Mailboxes(m) => Some(m.iter().map(|m| mailbox_key(m)).collect()),
        };
        // A watcher's socket always; a mail waiter's when its key is one
        // of the mailboxes delivered to (or the ring is for everyone).
        let wanted = |name: &str| match (key_of(name), &keys) {
            (_, None) | (None, _) => true,
            (Some(k), Some(keys)) => keys.contains(&k),
        };
        let names: Vec<_> = entries
            .filter_map(|entry| entry.inspect_err(ring_failed).ok())
            .map(|e| e.file_name())
            .filter(|n| n.to_str().is_some_and(|n| is_socket_name(n) && wanted(n)))
            .collect();
        if names.is_empty() {
            return 0;
        }
        let sender = match UnixDatagram::unbound().and_then(|sender| {
            sender.set_nonblocking(true)?;
            Ok(sender)
        }) {
            Ok(sender) => sender,
            Err(error) => {
                ring_failed(&error);
                return 0;
            }
        };
        let mut sent = 0;
        // Every one: a waiter left out would sleep until a later ring
        // reached it, with no safety poll to catch it by default.
        for name in names {
            let path = dir.join(name);
            match send_ring(&sender, &path) {
                Ok(_) => sent += 1,
                // A full queue already holds a ring: it counts as rung.
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => sent += 1,
                Err(e) => {
                    use std::io::ErrorKind::{ConnectionRefused, NotFound};
                    if matches!(e.kind(), ConnectionRefused | NotFound) {
                        remove_dead_socket(&path);
                    } else {
                        ring_failed(&e);
                    }
                }
            }
        }
        sent
    }
    #[cfg(not(unix))]
    {
        let _ = (store, rung);
        0
    }
}

/// Whether `meta` (read without following a link) is a folder `owner`
/// owns, closed to group and others.
#[cfg(unix)]
fn private(meta: &std::fs::Metadata, owner: Option<u32>) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.file_type().is_dir() && Some(meta.uid()) == owner && meta.mode() & 0o077 == 0
}

/// Removes the socket at `path`, and nothing that isn't one.
#[cfg(unix)]
fn remove_socket(path: &Path) {
    use std::os::unix::fs::FileTypeExt;
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        let _ = std::fs::remove_file(path);
    }
}

/// How old a socket that refuses a ring must be before a ring or a sweep
/// takes it for a dead waiter's. A waiter's socket file appears while its
/// bind is still under way, and a send in that instant is refused: removing
/// it then would leave a live waiter deaf until its safety poll. A commit
/// whose ring meets such a socket landed before the waiter's first look,
/// which sees it.
const DEAD_SOCKET_AGE: Duration = Duration::from_secs(2);

/// Removes the socket at `path` that refused a ring or a probe, once it is
/// older than [`DEAD_SOCKET_AGE`]. A younger one stays for a later ring or
/// sweep; until then a ring to it only fails.
#[cfg(unix)]
fn remove_dead_socket(path: &Path) {
    let young = std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|made| made.elapsed().ok())
        .is_some_and(|age| age < DEAD_SOCKET_AGE);
    if !young {
        remove_socket(path);
    }
}

thread_local! {
    /// The store whose commit is under way on this thread, and what it
    /// rings: set by the commit hook, taken by the WAL hook that follows
    /// it, and cleared by a rollback, so a commit that fails never leaves
    /// it behind.
    static COMMITTING: std::cell::RefCell<Option<(Arc<Path>, Rung)>> =
        const { std::cell::RefCell::new(None) };
    /// The write transaction under way on this thread that its code
    /// attributed ([`attribute`]): its connection's file, and the
    /// mailboxes it delivered to so far (`None`: it rings everyone). Taken
    /// by that connection's commit hook, and cleared by any rollback.
    static ATTRIBUTED: std::cell::RefCell<Option<(String, Option<BTreeSet<String>>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Starts attributing the write transaction `conn` just began (with
/// `BEGIN IMMEDIATE`, so its commit or rollback always runs a hook that
/// ends the attribution): its commit rings the waiters of the mailboxes
/// [`delivered`] names, plus the watchers, instead of everyone. Call it
/// only for a transaction whose every write that may show a waiter mail
/// is a delivery recorded with [`delivered`], or is marked with
/// [`rings_everyone`].
pub(crate) fn attribute(conn: &rusqlite::Connection) {
    let Some(file) = conn.path().filter(|p| !p.is_empty()) else {
        return;
    };
    let file = file.to_owned();
    ATTRIBUTED.with(|a| *a.borrow_mut() = Some((file, Some(BTreeSet::new()))));
}

/// The transaction under way stored mail for `mailbox`. A role's mailbox
/// is read by the waiters of the actors holding the role, which this
/// can't name: the commit rings everyone ([`delivered_to_role`] names
/// them).
pub(crate) fn delivered(mailbox: &str) {
    ATTRIBUTED.with(|a| {
        if let Some((_, Some(boxes))) = a.borrow_mut().as_mut() {
            if mailbox.starts_with("role:") {
                return;
            }
            boxes.insert(mailbox.to_owned());
        }
    });
    if mailbox.starts_with("role:") {
        rings_everyone();
    }
}

/// The transaction under way stored mail for the role `role`, which
/// `holders` hold (every actor with an active lease on it): the commit
/// rings the waiters armed for the role's mailbox and for each holder's.
pub(crate) fn delivered_to_role<'a>(role: &str, holders: impl IntoIterator<Item = &'a str>) {
    ATTRIBUTED.with(|a| {
        if let Some((_, Some(boxes))) = a.borrow_mut().as_mut() {
            boxes.insert(role.to_owned());
            boxes.extend(holders.into_iter().map(str::to_owned));
        }
    });
}

/// The transaction under way may show a waiter mail without delivering it
/// (it takes a role, say): its commit rings everyone.
pub(crate) fn rings_everyone() {
    ATTRIBUTED.with(|a| {
        if let Some((_, boxes)) = a.borrow_mut().as_mut() {
            *boxes = None;
        }
    });
}

/// What the commit on the connection to `file` rings: the attribution of
/// its transaction, taken; everyone when there is none.
fn rung_by_commit(file: Option<&str>) -> Rung {
    ATTRIBUTED.with(|a| {
        let mut a = a.borrow_mut();
        match (a.as_ref(), file) {
            (Some((attributed, _)), Some(file)) if attributed == file => {}
            _ => return Rung::All,
        }
        match a.take() {
            Some((_, Some(boxes))) => Rung::Mailboxes(boxes),
            _ => Rung::All,
        }
    })
}

/// Makes every commit on `conn` ring the waiters of the store at `store`,
/// once the commit is visible. The WAL hook this installs replaces SQLite's
/// automatic checkpoint, so it also checkpoints a WAL of 1 000 pages or
/// more, as that did. Install it last: a later `PRAGMA wal_autocheckpoint`
/// on the connection would remove it.
pub(crate) fn install(conn: &rusqlite::Connection, store: &Path) -> rusqlite::Result<()> {
    let store: Arc<Path> = Arc::from(store);
    // The file SQLite names this connection by, as [`attribute`] reads it.
    let file: Option<String> = conn.path().filter(|p| !p.is_empty()).map(str::to_owned);
    conn.commit_hook(Some(move || {
        let rung = rung_by_commit(file.as_deref());
        COMMITTING.with(|c| *c.borrow_mut() = Some((store.clone(), rung)));
        false
    }))?;
    conn.rollback_hook(Some(|| {
        COMMITTING.with(|c| *c.borrow_mut() = None);
        ATTRIBUTED.with(|a| *a.borrow_mut() = None);
    }))?;
    conn.wal_hook(Some(after_commit));
    Ok(())
}

/// Never fails: the commit has landed, and an error here would report it
/// as failed, so a caller would retry and write it twice.
fn after_commit(wal: &rusqlite::hooks::Wal, pages: std::ffi::c_int) -> rusqlite::Result<()> {
    if let Some((store, rung)) = COMMITTING.with(|c| c.borrow_mut().take()) {
        ring_to(&store, &rung);
    }
    if pages >= CHECKPOINT_PAGES {
        // As SQLite's default: a PASSIVE checkpoint, its outcome (BUSY
        // under a reader) ignored.
        let _ = wal.checkpoint();
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod ring_all_tests {
    use super::tests::{Dir, armed, soon};
    use super::{Woke, ring_all};

    #[test]
    fn ring_all_reaches_keyed_and_unkeyed_waiters_without_a_commit() {
        let dir = Dir::new();
        let path = dir.store();
        let mut keyed = armed(&path, Some("worker"));
        let mut watcher = armed(&path, None);
        assert_eq!(ring_all(&path), 2);
        assert_eq!(keyed.wait(soon(), None), Woke::Rung);
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use rusqlite::Connection;

    pub(super) struct Dir(PathBuf);
    impl Dir {
        /// Under `/tmp`, so the socket paths fit beside the store.
        pub(super) fn new() -> Self {
            Self::under(Path::new("/tmp"))
        }
        fn under(root: &Path) -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static N: AtomicU32 = AtomicU32::new(0);
            let d = root.join(format!(
                "mwk-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        pub(super) fn store(&self) -> PathBuf {
            self.0.join("s.sqlite")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn writer(path: &Path) -> Connection {
        let c = Connection::open(path).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        c.execute_batch("CREATE TABLE IF NOT EXISTS t (x INTEGER)")
            .unwrap();
        install(&c, path).unwrap();
        c
    }

    pub(super) fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn sockets(dir: &Path) -> usize {
        std::fs::read_dir(dir).map_or(0, |e| e.count())
    }

    pub(super) fn armed(path: &Path, mailbox: Option<&str>) -> Waiter {
        let mut w = Waiter::arm_for(path, mailbox);
        assert!(!w.polls(), "{:?}", w.take_notes());
        w
    }

    /// Not rung: the wait runs to its short deadline.
    fn quiet(w: &mut Waiter) {
        let until = Instant::now() + Duration::from_millis(300);
        assert_eq!(w.wait(until, None), Woke::Deadline);
    }

    /// One attributed write transaction on `c` that delivers to `boxes`.
    fn attributed(c: &mut Connection, boxes: &[&str]) {
        let tx = c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        attribute(&tx);
        for b in boxes {
            delivered(b);
        }
        tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn denied_doorbell_is_observable_after_one_committed_write() {
        for denial in [rustix::io::Errno::ACCESS, rustix::io::Errno::PERM] {
            let dir = Dir::new();
            let path = dir.store();
            let conn = writer(&path);
            let bells = folder(&path);
            make_private(&bells, store_owner(&path)).unwrap();
            let address = bells.join(socket_name(None));
            std::fs::write(&address, []).unwrap();
            SEND_ERROR.set(Some(denial));
            let before = stats();
            let (denied, other) = ring_failures_here();
            conn.execute("INSERT INTO t VALUES (1)", []).unwrap();
            assert!(
                SEND_ERROR.take().is_none(),
                "the WAL hook attempted delivery"
            );
            let after = stats();
            assert!(after.denied > before.denied && after.failed > before.failed);
            assert_eq!(last_rung_here(), Some(0));
            assert_eq!(ring_failures_here(), (denied + 1, other));
            assert!(address.exists(), "a denied doorbell stays registered");
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM t", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
    }

    #[test]
    fn cancel_pipe_interrupts_an_infinite_poll() {
        assert_eq!(poll_timeout(None), None);
        assert_eq!(
            poll_timeout(Some(STOP_SLICE)).unwrap(),
            STOP_SLICE.try_into().unwrap()
        );
        let (reader, writer) = std::io::pipe().unwrap();
        drop(writer);
        assert_eq!(
            block_with_cancel(&reader, None, None).unwrap(),
            Some(Woke::Stopped)
        );
    }

    #[test]
    fn a_commit_rings_only_the_mailboxes_it_delivered_to_and_the_watchers() {
        let d = Dir::new();
        let path = d.store();
        let mut c = writer(&path);
        let mut a = armed(&path, Some("a"));
        let mut b = armed(&path, Some("b"));
        let mut cc = armed(&path, Some("c"));
        let mut watcher = armed(&path, None);
        attributed(&mut c, &["b"]);
        assert_eq!(last_rung_here(), Some(2));
        assert_eq!(b.wait(soon(), None), Woke::Rung);
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        quiet(&mut a);
        quiet(&mut cc);
        // Delivering to nobody rings the watchers only.
        attributed(&mut c, &[]);
        assert_eq!(last_rung_here(), Some(1));
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        quiet(&mut b);
    }

    /// What no code attributed, a delivery to a role, or a write marked as
    /// showing mail some other way rings everyone; so does the next commit
    /// after an attributed transaction rolls back.
    #[test]
    fn an_unattributed_commit_rings_everyone() {
        let d = Dir::new();
        let path = d.store();
        let mut c = writer(&path);
        let mut a = armed(&path, Some("a"));
        let mut watcher = armed(&path, None);
        let mut everyone = |c: &mut Connection, write: &dyn Fn(&mut Connection)| {
            write(c);
            assert_eq!(last_rung_here(), Some(2));
            assert_eq!(a.wait(soon(), None), Woke::Rung);
            assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        };
        everyone(&mut c, &|c| {
            c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        });
        everyone(&mut c, &|c| attributed(c, &["role:reviewer"]));
        everyone(&mut c, &|c| {
            let tx = c
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            attribute(&tx);
            rings_everyone();
            tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
            tx.commit().unwrap();
        });
        everyone(&mut c, &|c| {
            let tx = c
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            attribute(&tx);
            tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
            drop(tx);
            c.execute("INSERT INTO t VALUES (2)", []).unwrap();
        });
        // An attribution begun on another store's connection never
        // narrows this one's commit.
        let other = Dir::new();
        let o = writer(&other.store());
        everyone(&mut c, &|c| {
            attribute(&o);
            c.execute("INSERT INTO t VALUES (3)", []).unwrap();
        });
        ATTRIBUTED.with(|a| *a.borrow_mut() = None);
    }

    /// `health` counts the waits a ring ended and those the safety poll
    /// ended, and says whether the latest wait's waiter polls and why. Its
    /// figures are the process's: nextest runs each test in its own.
    #[test]
    fn health_counts_waits_and_says_why_a_waiter_polls() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        let before = health();
        let mut w = armed(&path, Some("a")).with_safety_poll(Some(SHORT_SAFETY));
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        let h = health();
        assert_eq!(h.rings, before.rings + 1);
        assert_eq!((h.polls, h.reason), (Some(false), None));
        assert_eq!(w.wait(soon(), None), Woke::Safety);
        assert_eq!(health().safety_polls, before.safety_polls + 1);
        let mut p = Waiter::polling("no store to arm");
        assert_eq!(p.wait(soon(), None), Woke::Safety);
        let h = health();
        assert_eq!(h.safety_polls, before.safety_polls + 2);
        assert_eq!(h.polls, Some(true));
        assert_eq!(h.reason.as_deref(), Some("no store to arm"));
    }

    /// Every periodic wake is counted: a block ended only to ask the stop
    /// (`stop_looks`), and a wait the caller's deadline ended (`deadlines`),
    /// with the latest wait's longest block (`period_ms`, the poll gap while
    /// it polls) and how long its caller waits toward the deadline.
    #[test]
    fn health_counts_stop_looks_and_deadlines_with_their_intervals() {
        POLL_OVERRIDE.with(|p| p.set(Some((Duration::from_secs(5), Duration::from_secs(5)))));
        let before = health();
        let mut p = Waiter::polling("no store to arm");
        let until = Instant::now() + Duration::from_millis(700);
        let never: &dyn Fn() -> bool = &|| false;
        assert_eq!(p.wait(until, Some(never)), Woke::Deadline);
        let h = health();
        assert_eq!(h.deadlines, before.deadlines + 1);
        // 700 ms in 200 ms slices: three stop looks, then the deadline.
        assert_eq!(h.stop_looks, before.stop_looks + 3, "{h:?}");
        assert_eq!(h.period_ms, Some(5_000));
        let span = h.span_ms.unwrap();
        assert!((650..=700).contains(&span), "{span}");
        // Waiting again for the same deadline keeps the span from the first.
        assert_eq!(p.wait(until, Some(never)), Woke::Deadline);
        assert_eq!(health().span_ms, Some(span));
        // With no stop to ask, a block has no slices to count.
        let looks = health().stop_looks;
        let soon = Instant::now() + Duration::from_millis(250);
        assert_eq!(p.wait(soon, None), Woke::Deadline);
        assert_eq!(health().stop_looks, looks);
    }

    /// Earlier builds ring and sweep every name this one makes; a mail
    /// waiter's name carries its mailbox's key, a watcher's none.
    #[test]
    fn a_mail_waiters_name_carries_its_key_and_stays_a_socket_name() {
        let watcher = fresh_name();
        assert!(is_socket_name(&watcher));
        assert_eq!(key_of(&watcher), None);
        let key = mailbox_key("k-mail");
        let name = socket_name(Some(key));
        assert!(is_socket_name(&name), "{name}");
        assert_eq!(key_of(&name), Some(key));
        assert_ne!(socket_name(Some(key)), name, "each waiter's own");
    }

    #[test]
    fn a_commit_after_arming_rings_even_before_the_wait_starts() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        let mut w = Waiter::arm(&path);
        assert!(!w.polls(), "{:?}", w.take_notes());
        // The check found nothing; the send lands before the block.
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        let t = Instant::now();
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    /// A caller whose deadline is always past when it waits again (its own
    /// work outlasts its interval) still hears a queued ring and still gets
    /// its safety poll: the deadline never starves the store read.
    #[test]
    fn a_deadline_already_past_never_starves_the_ring_or_the_safety_poll() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        let mut w = Waiter::arm(&path).with_safety_poll(Some(SHORT_SAFETY));
        assert!(!w.polls(), "{:?}", w.take_notes());
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(Instant::now(), None), Woke::Rung);
        // Nothing queued: the past deadline returns at once until the safety
        // poll is due, and then the safety poll wins.
        let t = Instant::now();
        let mut woke = Vec::new();
        while t.elapsed() < Duration::from_secs(2) {
            let got = w.wait(Instant::now(), None);
            if got != Woke::Deadline {
                woke.push(got);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(woke, vec![Woke::Safety]);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        // The same for a waiter that polls.
        let mut p = Waiter::polling("test");
        let t = Instant::now();
        let mut polled = false;
        while t.elapsed() < Duration::from_secs(3) {
            if p.wait(Instant::now(), None) == Woke::Safety {
                polled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(polled, "a polling waiter with a past deadline never looked");
    }

    /// R4 through the public sequence: a commit made during the check
    /// (which itself saw nothing) ends the next block at once.
    #[test]
    fn a_commit_during_the_check_wakes_the_wait_for_at_once() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        let mut looks = 0;
        let t = Instant::now();
        let got = wait_for::<i64, rusqlite::Error>(
            &path,
            Instant::now() + Duration::from_secs(20),
            None,
            None,
            &mut |n| panic!("{n:?}"),
            || {
                looks += 1;
                let n: i64 = c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))?;
                if looks == 1 {
                    c.execute("INSERT INTO t VALUES (1)", [])?;
                }
                Ok((n > 0).then_some(n))
            },
        )
        .unwrap();
        assert_eq!(got, Waited::Found(1));
        assert_eq!(looks, 2);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    #[test]
    fn a_rolled_back_transaction_does_not_ring() {
        let d = Dir::new();
        let path = d.store();
        let mut c = writer(&path);
        let mut w = Waiter::arm(&path);
        let tx = c.transaction().unwrap();
        tx.execute("INSERT INTO t VALUES (1)", []).unwrap();
        tx.rollback().unwrap();
        assert_eq!(
            w.wait(Instant::now() + Duration::from_millis(150), None),
            Woke::Deadline
        );
        assert!(COMMITTING.with(|c| c.borrow().is_none()));
    }

    #[test]
    fn rings_coalesce_into_one_wake() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        let mut w = Waiter::arm(&path);
        for i in 0..5 {
            c.execute("INSERT INTO t VALUES (?1)", [i]).unwrap();
        }
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        assert_eq!(
            w.wait(Instant::now() + Duration::from_millis(100), None),
            Woke::Deadline
        );
    }

    #[test]
    fn every_waiter_is_rung_and_its_socket_goes_when_dropped() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        let mut a = Waiter::arm(&path);
        let mut b = Waiter::arm(&path);
        assert_eq!(sockets(&folder(&path)), 2);
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(a.wait(soon(), None), Woke::Rung);
        assert_eq!(b.wait(soon(), None), Woke::Rung);
        drop(a);
        drop(b);
        assert_eq!(sockets(&folder(&path)), 0);
    }

    /// Dates the socket at `path` back past [`DEAD_SOCKET_AGE`], as a
    /// waiter killed a while ago left it.
    fn age(path: &Path) {
        let then = std::time::SystemTime::now() - DEAD_SOCKET_AGE * 30;
        let secs = then
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let when = rustix::fs::Timespec {
            tv_sec: i64::try_from(secs).unwrap(),
            tv_nsec: 0,
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            path,
            &rustix::fs::Timestamps {
                last_access: when,
                last_modification: when,
            },
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }

    /// A socket that refuses a ring while it's young may be a waiter's
    /// still being bound: neither a ring nor a sweep removes it, and both
    /// do once it's old.
    #[test]
    fn a_young_socket_that_refuses_is_kept_until_it_is_old() {
        let d = Dir::new();
        let path = d.store();
        let dir = folder(&path);
        drop(Waiter::arm(&path));
        let young = dir.join(fresh_name());
        drop(UnixDatagram::bind(&young).unwrap());
        ring(&path);
        assert!(young.exists(), "a ring took a young socket for dead");
        drop(Waiter::arm(&path));
        assert!(young.exists(), "a sweep took a young socket for dead");
        age(&young);
        ring(&path);
        assert!(!young.exists());
        let swept = dir.join(fresh_name());
        drop(UnixDatagram::bind(&swept).unwrap());
        age(&swept);
        drop(Waiter::arm(&path));
        assert!(!swept.exists());
    }

    #[test]
    fn a_ring_removes_a_dead_waiters_socket_and_leaves_other_files() {
        let d = Dir::new();
        let path = d.store();
        let dir = folder(&path);
        drop(Waiter::arm(&path));
        // Bound, then closed without removing: what a SIGKILL leaves.
        let dead = dir.join(fresh_name());
        drop(UnixDatagram::bind(&dead).unwrap());
        age(&dead);
        std::fs::write(dir.join("notes"), b"x").unwrap();
        ring(&path);
        assert!(!dead.exists());
        assert!(dir.join("notes").exists());
    }

    #[test]
    fn arming_sweeps_dead_sockets_without_ringing_live_ones() {
        let d = Dir::new();
        let path = d.store();
        let mut live = Waiter::arm(&path);
        let dir = folder(&path);
        let dead = dir.join(fresh_name());
        drop(UnixDatagram::bind(&dead).unwrap());
        age(&dead);
        let _second = Waiter::arm(&path);
        assert!(!dead.exists());
        assert_eq!(sockets(&dir), 2);
        assert_eq!(
            live.wait(Instant::now() + Duration::from_millis(100), None),
            Woke::Deadline
        );
    }

    #[test]
    fn a_stop_predicate_ends_the_wait() {
        let d = Dir::new();
        let path = d.store();
        let mut w = Waiter::arm(&path);
        let t = Instant::now();
        assert_eq!(
            w.wait(soon(), Some(&|| t.elapsed() > Duration::from_millis(50))),
            Woke::Stopped
        );
        assert!(t.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_private_cancel_wake_interrupts_both_the_bell_and_its_polling_fallback() {
        let dir = Dir::new();
        let (socket, peer) = UnixDatagram::pair().unwrap();
        let armed = Waiter::new(
            Ok(Bell {
                socket,
                path: folder(&dir.store()).join(fresh_name()),
            }),
            None,
        );
        for waiter in [armed, Waiter::polling("no doorbell")] {
            let mut waiter = waiter.uncounted();
            waiter.gap = Duration::from_secs(2);
            let mut cancel = waiter.cancel_waker().expect("private cancel pipe");
            if !waiter.polls() {
                peer.send(&[1]).unwrap();
                assert_eq!(waiter.wait(soon(), None), Woke::Rung);
            }
            let at = std::thread::scope(|scope| {
                let sender = scope.spawn(move || {
                    std::thread::sleep(Duration::from_millis(30));
                    let at = Instant::now();
                    cancel.cancel();
                    at
                });
                assert_eq!(waiter.wait(soon(), None), Woke::Stopped);
                sender.join().unwrap()
            });
            assert!(at.elapsed() < Duration::from_millis(500));
        }
    }

    /// A rung wait asks its stop when woken, not every 200 ms: over a
    /// quiet half second, before its first check and at its deadline's
    /// last look only; a ring once the stop is set ends it at once.
    #[test]
    fn a_rung_wait_asks_its_stop_only_when_woken() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let d = Dir::new();
        let path = d.store();
        drop(armed(&path, Some("alice")));
        let asked = AtomicUsize::new(0);
        let set = AtomicBool::new(false);
        let stop = || {
            asked.fetch_add(1, Ordering::SeqCst);
            set.load(Ordering::SeqCst)
        };
        let until = Instant::now() + Duration::from_millis(500);
        let waited = wait_for_mailbox_rung(
            &path,
            Some("alice"),
            until,
            None,
            &stop,
            &mut |_| {},
            || Ok::<Option<()>, ()>(None),
        );
        assert_eq!(waited, Ok(Waited::Deadline));
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        let t = Instant::now();
        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                set.store(true, Ordering::SeqCst);
                ring(&path);
            });
            wait_for_mailbox_rung(
                &path,
                Some("alice"),
                soon(),
                None,
                &stop,
                &mut |_| {},
                || Ok::<Option<()>, ()>(None),
            )
        });
        assert_eq!(waited, Ok(Waited::Stopped));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    /// With no doorbell to ring, a rung wait asks its stop every 200 ms, as
    /// any wait does.
    #[test]
    fn a_rung_wait_that_polls_still_asks_its_stop_often() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        std::fs::write(folder(&path), b"in the way").unwrap();
        let t = Instant::now();
        let stop = || t.elapsed() > Duration::from_millis(50);
        let waited = wait_for_mailbox_rung(&path, None, soon(), None, &stop, &mut |_| {}, || {
            Ok::<Option<()>, ()>(None)
        });
        assert_eq!(waited, Ok(Waited::Stopped));
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn a_nudge_wakes_only_its_own_waiter_at_once() {
        let d = Dir::new();
        let path = d.store();
        let mut w = armed(&path, None);
        let mut other = armed(&path, None);
        let nudge = w.nudge();
        let sent = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            nudge.send();
            Instant::now()
        });
        // Long enough that only the nudge ends it.
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        let woke = Instant::now();
        let sent = sent.join().unwrap();
        assert!(woke.duration_since(sent) < Duration::from_millis(100));
        quiet(&mut other);
        // A polling waiter has no socket to reach: a nudge does nothing.
        Waiter::polling("test").nudge().send();
    }

    #[test]
    fn a_folder_that_cant_be_made_polls_and_says_why() {
        let d = Dir::new();
        // A file where the doorbell folder should be.
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        std::fs::write(folder(&path), b"in the way").unwrap();
        let mut w = Waiter::arm(&path);
        assert!(w.polls());
        let notes = w.take_notes();
        assert!(matches!(&notes[..], [Note::Polling(_)]), "{notes:?}");
        assert!(w.take_notes().is_empty(), "said once");
        let t = Instant::now();
        assert_eq!(w.wait(t + Duration::from_millis(30), None), Woke::Deadline);
    }

    /// A submodule's store (`<repo>/.git/modules/<a>/<b>/mdkg/`) of 73
    /// bytes still binds beside the store, where the folder name the first
    /// design used did not fit.
    #[test]
    fn a_submodule_length_store_path_binds_beside_the_store() {
        let d = Dir::new();
        let base = d.0.as_os_str().len();
        // `<d>/<pad>/mdkg/` is 73 bytes, as in a submodule's common dir.
        let pad = "p".repeat(73 - base - "//mdkg/".len());
        let common = d.0.join(pad).join("mdkg");
        std::fs::create_dir_all(&common).unwrap();
        let path = common.join("coord.sqlite");
        assert_eq!(folder(&path).as_os_str().len(), 73 + "wake".len());
        let c = writer(&path);
        let mut w = Waiter::arm(&path);
        assert!(!w.polls(), "{:?}", w.take_notes());
        assert_eq!(sockets(&folder(&path)), 1);
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Rung);
    }

    /// A store folder of more than 120 bytes, as a deep checkout's
    /// `.git/mdkg/`: sockets beside it wouldn't fit.
    fn deep_store(d: &Dir, name: &str) -> PathBuf {
        let deep = d.0.join(name).join("x".repeat(120));
        std::fs::create_dir_all(&deep).unwrap();
        deep.join("s.sqlite")
    }

    /// The runtime folders this thread's short doorbell folders go in.
    fn bases(bases: &[(&Path, bool)]) {
        let bases = bases.iter().map(|(p, o)| (p.to_path_buf(), *o)).collect();
        BASES_OVERRIDE.with(|b| *b.borrow_mut() = Some(bases));
    }

    /// R1: a store too deep for sockets beside it rings through a short
    /// folder under the runtime folder, named in a record beside the
    /// store; a second store gets its own folder.
    #[test]
    fn a_long_store_path_rings_through_a_short_folder() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new();
        let runtime = d.0.join("rt");
        bases(&[(&runtime, true)]);
        let path = deep_store(&d, "a");
        assert!(!fits(&folder(&path)));
        assert!(
            matches!(place(&path), Place::Polling(why) if why.contains("no short folder is recorded yet"))
        );
        let c = writer(&path);
        let mut w = armed(&path, None);
        let Place::Short {
            folder: short,
            beside,
        } = place(&path)
        else {
            panic!("{:?}", place(&path));
        };
        assert_eq!(beside, folder(&path));
        assert!(short.starts_with(&runtime), "{}", short.display());
        assert!(fits(&short));
        assert_eq!(sockets(&short), 1);
        assert!(!folder(&path).exists(), "nothing made beside the store");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&runtime), 0o700);
        assert_eq!(mode(&short), 0o700);
        assert_eq!(mode(&record_path(&path)), 0o600);
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        // A second waiter finds the same folder through the record, even
        // where its own runtime folder is another.
        bases(&[(&d.0.join("elsewhere"), true)]);
        let mut second = armed(&path, None);
        assert_eq!(sockets(&short), 2);
        c.execute("INSERT INTO t VALUES (2)", []).unwrap();
        assert_eq!(second.wait(soon(), None), Woke::Rung);
        // Another store gets another folder.
        bases(&[(&runtime, true)]);
        let other = deep_store(&d, "b");
        drop(armed(&other, None));
        let theirs = place(&other).folder().unwrap().to_path_buf();
        assert_ne!(theirs, short);
        assert!(place(&path).describe().contains("more than the OS allows"));
    }

    /// R1: when no runtime folder gives sockets that fit, the waiter polls
    /// and says why, naming each folder it tried.
    #[test]
    fn no_short_folder_that_fits_polls_and_says_why() {
        let d = Dir::new();
        let deep_base = d.0.join("y".repeat(100));
        std::fs::create_dir_all(&deep_base).unwrap();
        bases(&[(&deep_base, false), (&d.0.join("missing"), false)]);
        let path = deep_store(&d, "a");
        let mut w = Waiter::arm(&path);
        assert!(w.polls());
        let notes = w.take_notes();
        assert!(
            matches!(&notes[..], [Note::Polling(why)]
                if why.contains("more than the OS allows")
                    && why.contains("is too deep")
                    && why.contains("isn't a folder")),
            "{notes:?}"
        );
        assert!(!record_path(&path).exists());
    }

    /// A runtime folder where a folder can be made but
    /// no socket bound is never recorded; the next one is used.
    #[test]
    fn a_runtime_folder_that_refuses_sockets_is_skipped() {
        let d = Dir::new();
        let denied = d.0.join("rt1");
        let open = d.0.join("rt2");
        bases(&[(&denied, true), (&open, true)]);
        BIND_DENIED.with(|b| *b.borrow_mut() = Some(denied.clone()));
        let path = deep_store(&d, "a");
        let c = writer(&path);
        let mut w = armed(&path, None);
        let short = place(&path).folder().unwrap().to_path_buf();
        assert!(short.starts_with(&open), "{}", short.display());
        assert_eq!(bound(&short), 1);
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        // The probe left nothing behind in the folder that took sockets.
        let names: Vec<_> = std::fs::read_dir(&short)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        BIND_DENIED.with(|b| *b.borrow_mut() = None);
        drop(w);
        assert_eq!(bound(&short), 0);
    }

    /// A FIFO at the record's name is refused at once,
    /// never opened in a way that waits for a writer.
    #[test]
    fn a_fifo_record_is_refused_without_blocking() {
        let d = Dir::new();
        let runtime = d.0.join("rt");
        bases(&[(&runtime, true)]);
        let path = deep_store(&d, "a");
        let made = std::process::Command::new("mkfifo")
            .arg(record_path(&path))
            .status()
            .unwrap();
        assert!(made.success());
        let started = Instant::now();
        assert!(
            matches!(place(&path), Place::Polling(why) if why.contains("isn't a file")),
            "{:?}",
            place(&path)
        );
        assert_eq!(ring(&path), 0);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A record naming another store's folder (a
    /// repository copied with its `.git`) or any other folder is never
    /// used; the next waiter records this store's own folder.
    #[test]
    fn a_record_naming_another_stores_folder_is_replaced() {
        let d = Dir::new();
        let runtime = d.0.join("rt");
        bases(&[(&runtime, true)]);
        let first = deep_store(&d, "a");
        drop(armed(&first, None));
        let theirs = place(&first).folder().unwrap().to_path_buf();
        // A copy of the repository carries the first store's record.
        let copy = deep_store(&d, "b");
        std::fs::copy(record_path(&first), record_path(&copy)).unwrap();
        assert!(
            matches!(place(&copy), Place::Polling(why) if why.contains("not made for this store")),
            "{:?}",
            place(&copy)
        );
        assert_eq!(ring(&copy), 0);
        let w = armed(&copy, None);
        let ours = place(&copy).folder().unwrap().to_path_buf();
        assert_ne!(ours, theirs);
        assert_eq!(
            Some(ours.as_path()),
            w.bell.as_ref().ok().and_then(|b| b.path.parent())
        );
        assert_eq!(
            bound(&theirs),
            0,
            "nothing bound in the first store's folder"
        );
    }

    /// R1: a short folder that is a link, or not private, is never used;
    /// a record that is a link is never read (and is replaced, not
    /// followed, by the next waiter to arm).
    #[test]
    fn a_linked_short_folder_or_record_is_never_used() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new();
        let runtime = d.0.join("rt");
        bases(&[(&runtime, true)]);
        let path = deep_store(&d, "a");
        let elsewhere = d.0.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let linked = runtime.join(short_name(&path));
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        let mut w = Waiter::arm(&path);
        assert!(w.polls());
        assert!(matches!(&w.take_notes()[..], [Note::Polling(why)] if why.contains("private")));
        assert_eq!(sockets(&elsewhere), 0, "nothing bound through the link");
        std::fs::remove_file(&linked).unwrap();
        // A record that is a link: rings and `place` never follow it.
        let decoy = d.0.join("decoy");
        std::fs::write(&decoy, elsewhere.as_os_str().as_encoded_bytes()).unwrap();
        std::os::unix::fs::symlink(&decoy, record_path(&path)).unwrap();
        assert!(matches!(place(&path), Place::Polling(why) if why.contains("is a link")));
        assert_eq!(ring(&path), 0);
        let w = armed(&path, None);
        assert!(
            !std::fs::symlink_metadata(record_path(&path))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(&decoy).unwrap(),
            elsewhere.as_os_str().as_encoded_bytes()
        );
        assert_eq!(
            place(&path).folder(),
            w.bell.as_ref().ok().and_then(|b| b.path.parent())
        );
    }

    /// R1: a recorded short folder that was removed (a cleaned runtime
    /// folder) is made again at the next arm; a waiter whose folder the
    /// record no longer names binds again at its safety poll.
    #[test]
    fn a_removed_or_moved_short_folder_is_made_or_bound_again() {
        let d = Dir::new();
        let runtime = d.0.join("rt");
        bases(&[(&runtime, true)]);
        let path = deep_store(&d, "a");
        let c = writer(&path);
        let mut w = armed(&path, None).with_safety_poll(Some(SHORT_SAFETY));
        let first = place(&path).folder().unwrap().to_path_buf();
        std::fs::remove_dir_all(&runtime).unwrap();
        // Another waiter, with another runtime folder, records a new one.
        let moved = d.0.join("rt2");
        bases(&[(&moved, true)]);
        let mut other = armed(&path, None);
        let second = place(&path).folder().unwrap().to_path_buf();
        assert!(second.starts_with(&moved), "{}", second.display());
        assert_ne!(first, second);
        assert_eq!(w.wait(soon(), None), Woke::Safety);
        assert_eq!(sockets(&second), 2, "the first waiter bound again");
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        assert_eq!(other.wait(soon(), None), Woke::Rung);
        // The recorded folder removed: the next arm makes it again there.
        drop((w, other));
        std::fs::remove_dir_all(&second).unwrap();
        drop(armed(&path, None));
        assert!(second.is_dir());
    }

    /// `--read-only` makes no short folder and writes no record: it binds
    /// only in a recorded folder already there.
    #[test]
    fn read_only_binds_only_in_a_recorded_short_folder() {
        let d = Dir::new();
        let runtime = d.0.join("rt");
        bases(&[(&runtime, true)]);
        let path = deep_store(&d, "a");
        let ready = deep_store(&d, "b");
        drop(armed(&ready, None));
        crate::forbid_store_writes();
        let mut w = Waiter::arm(&path);
        assert!(w.polls());
        assert!(
            matches!(&w.take_notes()[..], [Note::Polling(why)] if why.contains("--read-only records no short folder"))
        );
        assert!(!record_path(&path).exists());
        drop(armed(&ready, None));
    }

    /// R2: a polling waiter backs off while it finds nothing, up to the
    /// longest gap, and a find starts it again from the first.
    #[test]
    fn a_polling_waiter_backs_off_and_a_find_resets_it() {
        let first = Duration::from_millis(10);
        let most = Duration::from_millis(80);
        POLL_OVERRIDE.with(|p| p.set(Some((first, most))));
        assert_eq!(backed_off(first), Duration::from_millis(20));
        assert_eq!(backed_off(Duration::from_millis(60)), most);
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        // A file where the doorbell folder should be: the waiter polls.
        std::fs::write(folder(&path), b"in the way").unwrap();
        let mut looks = 0;
        let deadline = Instant::now() + Duration::from_millis(700);
        let got = wait_for::<(), ()>(
            &path,
            deadline,
            Some(Duration::from_secs(60)),
            None,
            &mut |_| {},
            || {
                looks += 1;
                Ok(None)
            },
        );
        assert_eq!(got, Ok(Waited::Deadline));
        // 10, 20, 40, then every 80 ms: about 11 looks, where a fixed 10 ms
        // gap would be 70.
        assert!((6..=14).contains(&looks), "{looks} looks");
        let mut w = Waiter::arm(&path);
        assert!(w.polls());
        for _ in 0..4 {
            assert_eq!(
                w.wait(Instant::now() + Duration::from_secs(5), None),
                Woke::Safety
            );
        }
        assert_eq!(w.gap, most);
        w.found();
        assert_eq!(w.gap, first);
    }

    /// A doorbell folder that is a link, or open to others, is never used:
    /// waiters poll, and a ring neither follows it nor removes anything.
    #[test]
    fn a_linked_or_open_folder_is_never_used() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new();
        let path = d.store();
        let elsewhere = d.0.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dead = elsewhere.join(fresh_name());
        drop(UnixDatagram::bind(&dead).unwrap());
        std::os::unix::fs::symlink(&elsewhere, folder(&path)).unwrap();
        let mut w = Waiter::arm(&path);
        assert!(w.polls());
        assert!(matches!(&w.take_notes()[..], [Note::Polling(why)] if why.contains("private")),);
        ring(&path);
        assert!(dead.exists(), "nothing removed through the link");
        std::fs::remove_file(folder(&path)).unwrap();
        std::fs::create_dir(folder(&path)).unwrap();
        std::fs::set_permissions(folder(&path), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Waiter::arm(&path).polls());
    }

    /// A ring removes a dead socket, never another file with its name.
    #[test]
    fn a_ring_removes_only_sockets() {
        let d = Dir::new();
        let path = d.store();
        drop(Waiter::arm(&path));
        let file = folder(&path).join(fresh_name());
        std::fs::write(&file, b"data").unwrap();
        ring(&path);
        let _w = Waiter::arm(&path);
        assert!(file.exists());
    }

    /// Draining is bounded: a flood of rings costs a few extra wakes, never
    /// an unbounded loop.
    #[test]
    fn draining_takes_a_bounded_number_of_rings() {
        let d = Dir::new();
        let path = d.store();
        let mut w = Waiter::arm(&path);
        let sender = UnixDatagram::unbound().unwrap();
        // A full queue refuses a send at once instead of blocking it: on
        // Linux a blocking send to a full datagram socket waits for good.
        sender.set_nonblocking(true).unwrap();
        let socket = std::fs::read_dir(folder(&path))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let fill = || {
            let mut sent: usize = 0;
            while sent < 200 && sender.send_to(&[1], &socket).is_ok() {
                sent += 1;
            }
            sent
        };
        let sent = fill();
        // The bound holds however short the system's datagram queue is
        // (Linux's default holds 10, fewer than a wake takes): a drain
        // with room for fewer than were sent stops at its limit and leaves
        // the rest queued.
        assert!(sent >= 2, "{sent} rings queued");
        let Ok(bell) = w.bell.as_ref() else {
            panic!("the waiter is armed");
        };
        let most = sent / 2;
        assert_eq!(bell.drain_up_to(most), most);
        assert_eq!(bell.drain_up_to(sent), sent - most);
        assert_eq!(bell.drain_up_to(sent), 0);
        let sent = fill();
        let mut wakes = 0;
        while w.wait(Instant::now() + Duration::from_millis(50), None) == Woke::Rung {
            wakes += 1;
            assert!(wakes <= 4, "{wakes} wakes for {sent} rings");
        }
        assert!(wakes >= 1);
        assert!(
            wakes >= sent.div_ceil(MOST_DRAINED + 1),
            "{wakes} wakes for {sent} rings"
        );
    }

    /// A ring reaches every waiter, past the 256 a ring once stopped at:
    /// with no safety poll, a waiter left out would sleep on.
    #[test]
    fn a_ring_reaches_every_waiter_however_many() {
        let d = Dir::new();
        let path = d.store();
        let mut all: Vec<Waiter> = (0..MANY).map(|_| Waiter::arm(&path)).collect();
        assert!(all.iter().all(|w| !w.polls()));
        ring(&path);
        let rung = all
            .iter_mut()
            .filter_map(|w| {
                (w.wait(Instant::now() + Duration::from_millis(1), None) == Woke::Rung)
                    .then_some(())
            })
            .count();
        assert_eq!(rung, MANY);
    }

    /// More waiters than a ring once reached.
    const MANY: usize = 276;

    /// However many watchers there are, a targeted ring reaches the mail
    /// waiters it names and every watcher, and no other mail waiter.
    #[test]
    fn a_targeted_ring_reaches_its_mail_waiters_and_every_watcher() {
        let d = Dir::new();
        let path = d.store();
        let mut c = writer(&path);
        let watchers: Vec<Waiter> = (0..MANY).map(|_| Waiter::arm(&path)).collect();
        assert!(watchers.iter().all(|w| !w.polls()));
        let mut a = armed(&path, Some("a"));
        let mut b = armed(&path, Some("b"));
        for _ in 0..4 {
            attributed(&mut c, &["a"]);
            assert_eq!(last_rung_here(), Some(MANY as u64 + 1));
            assert_eq!(a.wait(soon(), None), Woke::Rung);
        }
        quiet(&mut b);
    }

    /// A ring for named mailboxes, with no commit, reaches their waiters
    /// and every watcher, however many, every time; a waiter of another
    /// mailbox isn't rung.
    #[test]
    fn a_ring_for_mailboxes_reaches_their_waiters_however_many() {
        let d = Dir::new();
        let path = d.store();
        drop(writer(&path));
        let watchers: Vec<Waiter> = (0..MANY).map(|_| Waiter::arm(&path)).collect();
        assert!(watchers.iter().all(|w| !w.polls()));
        let mut a = armed(&path, Some("a"));
        let mut b = armed(&path, Some("b"));
        for _ in 0..4 {
            assert_eq!(ring_mailboxes(&path, ["a"]), MANY + 1);
            assert_eq!(a.wait(soon(), None), Woke::Rung);
        }
        quiet(&mut b);
    }

    /// A writer that doesn't ring is found at the first look after the
    /// safety poll; the waiter says so once and polls from then on.
    #[test]
    fn a_writer_that_doesnt_ring_is_noted_once_and_the_waiter_polls() {
        let d = Dir::new();
        let path = d.store();
        // No hooks: a writer from before the doorbell.
        let c = Connection::open(&path).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        c.execute_batch("CREATE TABLE t (x INTEGER)").unwrap();
        let mut w = Waiter::arm(&path).with_safety_poll(Some(SHORT_SAFETY));
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Safety);
        w.found();
        assert_eq!(w.take_notes(), vec![Note::Missed]);
        assert!(w.polls());
        w.found();
        assert!(w.take_notes().is_empty(), "said once");
        // A rung find is no miss.
        let mut rung = Waiter::arm(&path);
        ring(&path);
        assert_eq!(rung.wait(soon(), None), Woke::Rung);
        rung.found();
        assert!(rung.take_notes().is_empty());
        assert!(!rung.polls());
    }

    /// The safety poll is a machine's opt-in: with none set, an idle wait
    /// on the doorbell runs to its deadline with no timed look, and a
    /// write that didn't ring (a sandboxed writer's) is seen at the next
    /// ring, such as the one a supervisor sends after each turn.
    #[test]
    fn with_no_safety_poll_a_missed_write_is_seen_at_the_next_ring() {
        let d = Dir::new();
        let path = d.store();
        // No hooks: a writer whose rings never arrive.
        let c = Connection::open(&path).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        c.execute_batch("CREATE TABLE t (x INTEGER)").unwrap();
        let mut w = armed(&path, Some("rev"));
        let count = || -> i64 {
            Connection::open(&path)
                .unwrap()
                .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count(), 0);
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        let before = health();
        let began = Instant::now();
        let until = began + Duration::from_millis(600);
        assert_eq!(w.wait(until, None), Woke::Deadline);
        assert!(Instant::now() >= until, "no earlier wake");
        let h = health();
        assert_eq!(h.period_ms, None, "no timer: {h:?}");
        assert_eq!(h.safety_polls, before.safety_polls, "{h:?}");
        // The turn's end: one ring for whatever the turn wrote.
        ring(&path);
        assert_eq!(w.wait(soon(), None), Woke::Rung);
        assert_eq!(count(), 1, "the look after the ring sees the write");
        w.found();
        assert!(w.take_notes().is_empty(), "a rung find is no miss");
        assert!(!w.polls());
    }

    /// With no safety poll, a store replaced under a waiter is seen at the
    /// ring that follows (a restore rings), once.
    #[test]
    fn with_no_safety_poll_a_replaced_store_is_stale_at_the_next_ring() {
        let d = Dir::new();
        let path = d.store();
        drop(writer(&path));
        let mut w = armed(&path, None);
        let fresh = d.0.join("fresh.sqlite");
        drop(writer(&fresh));
        std::fs::rename(&fresh, &path).unwrap();
        ring(&path);
        assert_eq!(w.wait(soon(), None), Woke::Stale);
        ring(&path);
        assert_eq!(w.wait(soon(), None), Woke::Rung);
    }

    /// A socket someone removed is bound again at the safety poll, and
    /// rings reach the new one.
    #[test]
    fn a_removed_socket_is_bound_again_at_the_safety_poll() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        let mut w = Waiter::arm(&path).with_safety_poll(Some(SHORT_SAFETY));
        std::fs::remove_dir_all(folder(&path)).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Safety);
        assert!(w.take_notes().is_empty());
        assert_eq!(sockets(&folder(&path)), 1);
        c.execute("INSERT INTO t VALUES (1)", []).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Rung);
    }

    /// The safety poll counts from the last look, so a caller whose own
    /// deadlines come sooner (a watch's heartbeat) still reaches it.
    #[test]
    fn the_safety_poll_outlasts_shorter_deadlines() {
        let d = Dir::new();
        let path = d.store();
        let mut w = Waiter::arm(&path).with_safety_poll(Some(SHORT_SAFETY));
        let mut woke = Vec::new();
        for _ in 0..6 {
            woke.push(w.wait(Instant::now() + Duration::from_millis(20), None));
        }
        assert!(woke.contains(&Woke::Safety), "{woke:?}");
    }

    /// A store replaced mid-wait is reported once, at the safety poll.
    #[test]
    fn a_replaced_store_is_stale_once() {
        let d = Dir::new();
        let path = d.store();
        drop(writer(&path));
        let mut w = Waiter::arm(&path).with_safety_poll(Some(SHORT_SAFETY));
        let fresh = d.0.join("fresh.sqlite");
        drop(writer(&fresh));
        std::fs::rename(&fresh, &path).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Stale);
        assert_eq!(w.wait(soon(), None), Woke::Safety);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Stale);
    }

    /// A check that fails on a store removed or replaced under it ends the
    /// wait stale, for the caller to open the store again; a check that
    /// fails on the store it armed for ends it with the error.
    #[test]
    fn a_check_that_fails_on_a_replaced_store_is_stale() {
        let d = Dir::new();
        let path = d.store();
        drop(writer(&path));
        let mut note = |_: &Note| {};
        let failed = wait_for(&path, soon(), None, None, &mut note, || {
            Err::<Option<()>, _>("disk I/O error")
        });
        assert_eq!(failed, Err("disk I/O error"));
        let removed = wait_for(&path, soon(), None, None, &mut note, || {
            std::fs::remove_file(&path).unwrap();
            Err::<Option<()>, _>("disk I/O error")
        });
        assert_eq!(removed, Ok(Waited::Stale));
        drop(writer(&path));
        let fresh = d.0.join("fresh.sqlite");
        let swapped = wait_for(&path, soon(), None, None, &mut note, || {
            drop(writer(&fresh));
            std::fs::rename(&fresh, &path).unwrap();
            Err::<Option<()>, _>("disk I/O error")
        });
        assert_eq!(swapped, Ok(Waited::Stale));
    }

    /// R2's idle cost: with nothing written, a caller's loop looks at the
    /// store once and then blocks until its deadline, with no busy loop.
    #[test]
    fn an_idle_waiter_looks_once_and_then_blocks() {
        let d = Dir::new();
        let path = d.store();
        let stops = std::cell::Cell::new(0);
        let stop = || {
            stops.set(stops.get() + 1);
            false
        };
        let mut looks = 0;
        let deadline = Instant::now() + Duration::from_millis(800);
        let got = wait_for::<(), ()>(&path, deadline, None, Some(&stop), &mut |_| {}, || {
            looks += 1;
            Ok(None)
        });
        assert_eq!(got, Ok(Waited::Deadline));
        // The first look, and the last one at the deadline.
        assert_eq!(looks, 2);
        assert!(Instant::now() >= deadline);
        // The stop predicate is asked about every 200 ms, never in a spin.
        assert!(stops.get() <= 8, "{}", stops.get());
    }

    /// A hook never fails a commit, even when the checkpoint it runs is
    /// refused by a reader pinning the WAL, and the WAL stays bounded once
    /// the reader lets go.
    #[test]
    fn checkpoints_never_fail_a_commit_and_keep_the_wal_bounded() {
        let d = Dir::new();
        let path = d.store();
        let c = writer(&path);
        c.pragma_update(None, "synchronous", "OFF").unwrap();
        let reader = Connection::open(&path).unwrap();
        let pad = "x".repeat(3000);
        {
            // Pinned: every checkpoint in here is BUSY or partial.
            reader.execute_batch("BEGIN").unwrap();
            let _: i64 = reader
                .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
                .unwrap();
            for _ in 0..1500 {
                c.execute("INSERT INTO t VALUES (?1)", [&pad]).unwrap();
            }
            reader.execute_batch("COMMIT").unwrap();
        }
        let wal = PathBuf::from(format!("{}-wal", path.display()));
        let pinned = std::fs::metadata(&wal).unwrap().len();
        // An idle reader stays open while the WAL is reused: 5 000 more
        // commits (some 60 MB of frames) fit in what the pinned ones left.
        for _ in 0..5000 {
            c.execute("INSERT INTO t VALUES (?1)", [&pad]).unwrap();
        }
        let after = std::fs::metadata(&wal).unwrap().len();
        assert!(after <= pinned + 4 * 1024 * 1024, "{pinned} then {after}");
        drop(reader);
    }

    #[test]
    fn socket_names_are_only_ours() {
        assert!(is_socket_name(&fresh_name()));
        assert!(is_socket_name("w0123456789abcdef"));
        assert!(!is_socket_name("w0123456789abcde"));
        assert!(!is_socket_name("x0123456789abcdef"));
        assert!(!is_socket_name("w0123456789abcdeg"));
        assert!(!is_socket_name("notes"));
        assert_ne!(fresh_name(), fresh_name());
    }

    #[test]
    fn deadline_drain_recovers_queued_ring_and_clears_after_safety() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        let mut waiter = Waiter::arm_for(&path, Some("box"));
        waiter.after_safety = true;
        let mut used = false;
        let mut notes = Vec::new();
        let mut checks = 0usize;
        let deadline = Instant::now() + Duration::from_millis(20);
        let got: Result<Waited<&str>, ()> = waiter.wait_for_rung_bounded(
            deadline,
            None,
            Some(&mut used),
            &mut |n| notes.push(n.clone()),
            || {
                checks += 1;
                if checks == 1 {
                    // Simulate E1 committing & ringing while check crosses deadline.
                    ring_mailboxes(&path, ["box"]);
                    std::thread::sleep(Duration::from_millis(30));
                    Ok(None)
                } else {
                    Ok(Some("E1"))
                }
            },
        );
        assert_eq!(got, Ok(Waited::Found("E1")));
        assert!(used, "one-shot budget should be consumed");
        assert_eq!(checks, 2, "initial check + single bounded final check");
        assert!(
            !notes.iter().any(|n| matches!(n, Note::Missed)),
            "real drained ring must clear after_safety: {notes:?}"
        );
    }

    #[test]
    fn deadline_drain_budget_is_not_replenished_across_reopens() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"v1").unwrap();
        let waiter = Waiter::arm_for(&path, Some("box"));
        let mut used = false;
        let mut checks = 0usize;
        let past = Instant::now() - Duration::from_millis(1);
        let first = waiter.wait_for_rung_bounded::<(), ()>(
            past,
            None,
            Some(&mut used),
            &mut |_| {},
            || {
                checks += 1;
                // Atomically replace store and ring before returning empty past deadline.
                let tmp = path.with_extension("tmp");
                std::fs::write(&tmp, b"v2").unwrap();
                std::fs::rename(&tmp, &path).unwrap();
                ring_mailboxes(&path, ["box"]);
                Ok(None)
            },
        );
        assert_eq!(first, Ok(Waited::Stale));
        assert!(used);
        assert_eq!(checks, 1);

        // Reopened waiter inherits `used == true`: even with another queued ring
        // past deadline, it must not drain or run a second check.
        let reopened = Waiter::arm_for(&path, Some("box"));
        let mut reopened_checks = 0usize;
        let second = reopened.wait_for_rung_bounded::<(), ()>(
            past,
            None,
            Some(&mut used),
            &mut |_| {},
            || {
                reopened_checks += 1;
                ring_mailboxes(&path, ["box"]);
                Ok(None)
            },
        );
        assert_eq!(second, Ok(Waited::Deadline));
        assert_eq!(reopened_checks, 1);
    }

    #[test]
    fn zero_timeout_none_budget_is_single_probe() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        let waiter = Waiter::arm_for(&path, Some("box"));
        let mut checks = 0usize;
        let past = Instant::now() - Duration::from_millis(1);
        let got = waiter.wait_for_rung_bounded::<(), ()>(past, None, None, &mut |_| {}, || {
            checks += 1;
            ring_mailboxes(&path, ["box"]);
            Ok(None)
        });
        assert_eq!(got, Ok(Waited::Deadline));
        assert_eq!(checks, 1, "--timeout 0 must stay a pure single probe");
    }

    #[test]
    fn shared_deadline_budget_charges_both_block_until_and_wait_armed() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        let mut waiter = Waiter::arm_for(&path, Some("box"));
        let mut used = false;
        let past = Instant::now() - Duration::from_millis(1);
        ring_mailboxes(&path, ["box"]);
        // First deadline drain happens inside block_until and consumes `used`.
        assert_eq!(
            waiter.wait_bounded(Some(past), None, Some(&mut used)),
            Woke::Rung
        );
        assert!(used, "block_until expiry drain must consume shared budget");

        // A second expiry drain in block_until with the same budget must not drain.
        ring_mailboxes(&path, ["box"]);
        assert_eq!(
            waiter.wait_bounded(Some(past), None, Some(&mut used)),
            Woke::Deadline
        );

        // And wait_armed with the same consumed budget must not drain either.
        let mut checks = 0usize;
        let got = waiter.wait_for_rung_bounded::<(), ()>(
            past,
            None,
            Some(&mut used),
            &mut |_| {},
            || {
                checks += 1;
                ring_mailboxes(&path, ["box"]);
                Ok(None)
            },
        );
        assert_eq!(got, Ok(Waited::Deadline));
        assert_eq!(checks, 1);
    }

    #[test]
    fn deadline_replacement_ring_counts_as_rung_not_safety_poll() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"v1").unwrap();
        let mut waiter = Waiter::arm_for(&path, Some("box"));
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, b"v2").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        ring_mailboxes(&path, ["box"]);
        let before = health();
        let woke = waiter.drain_at_deadline();
        let after = health();
        assert_eq!(woke, Woke::Stale);
        assert!(
            after.rings > before.rings,
            "expected rings increment: before={before:?} after={after:?}"
        );
        assert_eq!(
            after.safety_polls, before.safety_polls,
            "drained replacement ring must not count as safety_poll"
        );
    }

    #[test]
    fn empty_first_expiry_drain_consumes_budget_and_blocks_second_drain() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        let mut waiter = Waiter::arm_for(&path, Some("box"));
        let mut used = false;
        let past = Instant::now() - Duration::from_millis(1);
        // Empty expiry drain in block_until must still consume `used`.
        assert_eq!(
            waiter.wait_bounded(Some(past), None, Some(&mut used)),
            Woke::Deadline
        );
        assert!(used, "empty expiry drain must consume shared budget");
        // Subsequent recheck that rings past deadline must NOT drain again.
        let mut checks = 0usize;
        let got = waiter.wait_for_rung_bounded::<(), ()>(
            past,
            None,
            Some(&mut used),
            &mut |_| {},
            || {
                checks += 1;
                ring_mailboxes(&path, ["box"]);
                Ok(None)
            },
        );
        assert_eq!(got, Ok(Waited::Deadline));
        assert_eq!(checks, 1);
    }

    #[test]
    fn coincident_expired_safety_and_deadline_respects_one_shot_budget() {
        let d = Dir::new();
        let path = d.store();
        std::fs::write(&path, b"").unwrap();
        let past = Instant::now() - Duration::from_millis(5);
        let mut waiter =
            Waiter::arm_for(&path, Some("box")).with_safety_poll(Some(Duration::from_millis(1)));
        waiter.next_safety = Some(past);
        let mut used = false;
        ring_mailboxes(&path, ["box"]);
        // First call handles expired caller deadline before safety() and consumes `used`.
        assert_eq!(
            waiter.wait_bounded(Some(past), None, Some(&mut used)),
            Woke::Rung
        );
        assert!(used);
        // Second call with coincident expired safety + caller deadline must not bypass `used`.
        waiter.next_safety = Some(past);
        ring_mailboxes(&path, ["box"]);
        assert_eq!(
            waiter.wait_bounded(Some(past), None, Some(&mut used)),
            Woke::Deadline
        );
    }

    /// B7 R1: a waiter limited to an existing folder makes none beside the
    /// store. It binds in one a marking waiter made, and when that folder
    /// is removed mid-wait it polls from the safety poll on, making none.
    #[test]
    fn an_existing_only_waiter_polls_when_its_folder_goes_and_makes_none() {
        let d = Dir::new();
        let path = d.store();
        let _c = writer(&path);
        let polls_making_none = |w: &mut Waiter| {
            assert!(w.polls());
            let notes = w.take_notes();
            assert!(
                matches!(&notes[..], [Note::Polling(why)]
                    if why.contains("this wait makes no doorbell folder")),
                "{notes:?}"
            );
            assert!(!folder(&path).exists(), "no folder made beside the store");
        };
        polls_making_none(&mut Waiter::arm_for_existing(&path, Some("a")));
        // A marking waiter makes the folder; a limited one binds in it.
        drop(armed(&path, Some("a")));
        let mut w = Waiter::arm_for_existing(&path, Some("a")).with_safety_poll(Some(SHORT_SAFETY));
        assert!(!w.polls(), "{:?}", w.take_notes());
        assert_eq!(sockets(&folder(&path)), 1);
        std::fs::remove_dir_all(folder(&path)).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Safety);
        polls_making_none(&mut w);
    }

    /// B7 R1: on a store too deep for sockets beside it, a waiter limited
    /// to an existing folder makes no short folder and writes no record.
    /// It binds in a recorded one that is there, and once that folder is
    /// removed it polls, making none and keeping the record as it was.
    #[test]
    fn an_existing_only_waiter_on_a_deep_store_makes_no_short_folder() {
        let d = Dir::new();
        let runtime = d.0.join("rt");
        bases(&[(&runtime, true)]);
        let path = deep_store(&d, "a");
        let _c = writer(&path);
        let mut w = Waiter::arm_for_existing(&path, None);
        assert!(w.polls());
        let notes = w.take_notes();
        assert!(
            matches!(&notes[..], [Note::Polling(why)]
                if why.contains("this wait records no short folder")),
            "{notes:?}"
        );
        assert!(!runtime.exists(), "no runtime folder made");
        assert!(!record_path(&path).exists(), "no record written");
        assert!(!folder(&path).exists(), "nothing made beside the store");
        // A marking waiter makes and records a short folder; a limited
        // waiter reuses it.
        drop(armed(&path, None));
        let short = place(&path).folder().unwrap().to_path_buf();
        assert!(short.starts_with(&runtime), "{}", short.display());
        let record = std::fs::read(record_path(&path)).unwrap();
        let mut w = Waiter::arm_for_existing(&path, None).with_safety_poll(Some(SHORT_SAFETY));
        assert!(!w.polls(), "{:?}", w.take_notes());
        assert_eq!(sockets(&short), 1);
        // Removed mid-wait, it isn't made again, at the rebind or the next arm.
        std::fs::remove_dir_all(&short).unwrap();
        assert_eq!(w.wait(soon(), None), Woke::Safety);
        assert!(w.polls());
        assert!(
            matches!(&w.take_notes()[..], [Note::Polling(_)]),
            "one polling note"
        );
        assert!(Waiter::arm_for_existing(&path, None).polls());
        assert!(!short.exists(), "the short folder isn't made again");
        assert_eq!(std::fs::read(record_path(&path)).unwrap(), record);
        assert!(!folder(&path).exists());
    }

    const SHORT_SAFETY: Duration = Duration::from_millis(50);
}

#[cfg(test)]
thread_local! {
    /// A polling waiter's first and longest gaps, for this thread's tests.
    static POLL_OVERRIDE: Cell<Option<(Duration, Duration)>> = const { Cell::new(None) };
    /// The runtime folders a short doorbell folder may go in.
    static BASES_OVERRIDE: std::cell::RefCell<Option<Vec<(PathBuf, bool)>>> =
        const { std::cell::RefCell::new(None) };
    /// Folders under this one can be made but not bound in, as a
    /// sandbox's rule may have it.
    static BIND_DENIED: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}
