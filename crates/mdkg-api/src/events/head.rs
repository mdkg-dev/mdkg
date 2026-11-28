//! The graph's head, followed by event: `mdkg.graph.head_changed` (A9),
//! the ephemeral hint an event watch gives when the graph ref's tip (in
//! ref mode) or the checkout's `HEAD` moves. A head read runs git only
//! when the ref's files changed ([`GatedHead`]), and a watch of the ref's
//! folders ([`HeadWatch`]) rings the watcher's doorbell when they do, so
//! following the head takes no timer. `msg watch` and the in-process
//! subscription (`msg.watch`) both follow it through this module.

use std::io;
use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::wake::Nudge;
use mdkg_format::{Code, Diagnostic};

/// The event type of a move of the graph's head.
pub const HEAD_CHANGED: &str = "mdkg.graph.head_changed";

/// What one read of the graph's head finds: the commit it names, or `None`
/// while it names none (an unborn `HEAD`, a graph ref not made yet). A read
/// that fails is an error, which changes nothing.
pub type HeadRead = io::Result<Option<String>>;

/// The commit `refname` names in `top`, read without starting git where
/// it can be ([`crate::leases::status::commit_named`]).
pub fn read_head(top: &Path, refname: &str) -> HeadRead {
    crate::leases::status::commit_named(top, refname)
}

/// The graph's head as the stream last saw it, read again at each wake.
/// This is the graph ref's tip in ref mode or the checkout's `HEAD`.
/// The stream sends the ephemeral hint `mdkg.graph.head_changed` (A9) at
/// startup and each time the head changes, with `head` null while it
/// names no commit. The hint is never replayed.
#[derive(Debug)]
pub struct GraphHead<R> {
    graph: String,
    read: R,
    /// `None` until a read succeeds; then what it found.
    last: Option<Option<String>>,
}

impl<R: FnMut() -> HeadRead> GraphHead<R> {
    pub fn new(graph: String, read: R) -> Self {
        Self {
            graph,
            read,
            last: None,
        }
    }

    /// The graph's id.
    pub fn graph(&self) -> &str {
        &self.graph
    }

    /// The head to announce (`None` inside: it names no commit): what the
    /// first read that succeeds finds, where the stream starts; after
    /// that, what differs from the last read. A read that fails changes
    /// nothing.
    pub fn moved(&mut self) -> Option<Option<String>> {
        let head = (self.read)().ok()?;
        let was = self.last.replace(head.clone());
        (was.as_ref() != Some(&head)).then_some(head)
    }
}

/// The most symbolic refs git follows from one name before it gives up
/// (its `SYMREF_MAXDEPTH`).
const SYMREF_DEPTH: usize = 5;

/// The files a head read depends on, so a stream reads the head with git
/// only when one of them changed: for `HEAD`,
/// the worktree's own `HEAD` file, the loose refs it leads to when it's
/// symbolic, and `packed-refs`; for a full ref name, its loose file (and
/// any it leads to) and `packed-refs`. A linked worktree's `HEAD` and per-worktree refs are in
/// its own git folder, every other ref in the common one. `None` (every
/// tick reads with git, as before) for a repository whose refs are in a
/// reftable or for a name that isn't `HEAD` or a full ref.
#[derive(Debug)]
pub struct HeadFiles {
    git_dir: PathBuf,
    common: PathBuf,
    refname: String,
}

/// One file's stat: modification time, size and inode; `None` while the
/// file doesn't exist.
type FileStamp = Option<(std::time::SystemTime, u64, u64)>;

impl HeadFiles {
    pub fn of(top: &Path, refname: &str) -> Option<Self> {
        if refname != "HEAD" && !refname.starts_with("refs/") {
            return None;
        }
        let checkout = mdkg_git::checked_worktree(top).ok()?;
        if checkout.common.join("reftable").exists() {
            return None;
        }
        Some(Self {
            git_dir: checkout.git_dir,
            common: checkout.common,
            refname: refname.to_owned(),
        })
    }

    /// Where a full ref's loose file is: a per-worktree ref in the
    /// worktree's git folder, any other in the common one.
    fn loose(&self, name: &str) -> Option<PathBuf> {
        // A name git would refuse never reaches a path.
        if name
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return None;
        }
        let own = ["refs/worktree/", "refs/bisect/", "refs/rewritten/"]
            .iter()
            .any(|p| name.starts_with(p));
        Some(if own { &self.git_dir } else { &self.common }.join(name))
    }

    /// Every file the head read depends on, `None` when one can't be read
    /// (so the head is read with git). A symbolic ref is followed, file by
    /// file, to the ref that names a commit, as deep as git follows one
    /// ([`SYMREF_DEPTH`]); a deeper chain, or a target outside `refs/`,
    /// reads with git.
    fn chain(&self) -> Option<Vec<PathBuf>> {
        let mut files = Vec::new();
        let mut next = if self.refname == "HEAD" {
            self.git_dir.join("HEAD")
        } else {
            self.loose(&self.refname)?
        };
        let mut resolved = false;
        for _ in 0..=SYMREF_DEPTH {
            files.push(next.clone());
            match std::fs::read(&next) {
                Ok(text) => match text.strip_prefix(b"ref: ") {
                    Some(target) => {
                        let target = std::str::from_utf8(target).ok()?.trim_end();
                        if !target.starts_with("refs/") {
                            return None;
                        }
                        next = self.loose(target)?;
                    }
                    None => {
                        resolved = true;
                        break;
                    }
                },
                // Packed, or not made yet: packed-refs holds no symbolic
                // ref, so the chain ends here.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    resolved = true;
                    break;
                }
                Err(_) => return None,
            }
        }
        if !resolved {
            return None;
        }
        files.push(self.common.join("packed-refs"));
        Some(files)
    }

    /// The stats of every file in the [`chain`](Self::chain).
    fn stamp(&self) -> Option<Vec<FileStamp>> {
        self.chain()?
            .iter()
            .map(|f| match std::fs::metadata(f) {
                Ok(m) => Some(Some((m.modified().ok()?, m.len(), inode(&m)))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
                Err(_) => None,
            })
            .collect()
    }

    /// The folders whose entries change when the head can move: the
    /// nearest existing folder of each file in the [`chain`](Self::chain).
    /// git writes a ref, `HEAD` and `packed-refs` to a lock file and
    /// renames it into place, so a move shows as a change to a folder's
    /// entries; a branch made in a folder that doesn't exist yet shows as
    /// that folder's creation in the nearest one that does.
    fn folders(&self) -> Option<Vec<PathBuf>> {
        let mut folders = std::collections::BTreeSet::new();
        for file in self.chain()? {
            let mut folder = file.parent()?;
            while !folder.is_dir() {
                folder = folder.parent()?;
            }
            folders.insert(folder.to_path_buf());
        }
        Some(folders.into_iter().collect())
    }
}

/// Rings a watcher's own doorbell socket when a folder the head's ref
/// depends on changes ([`HeadFiles::folders`]), so the watcher reads the
/// head (stat-gated, with git only when the files changed) at that wake,
/// not on a timer. Its thread blocks in the operating system's watch
/// (kqueue, inotify) with no timeout: it takes no timed wake. After each
/// change it watches the head's folders afresh, then rings, so a move in
/// a folder it only now watches is read too: a switch of branch moves the
/// folders, and a folder removed and made again under the same name (refs
/// packed, then a loose ref written) is a new folder the old watch doesn't
/// see. Dropping the `HeadWatch` ends its thread and closes its watch:
/// the thread also waits on a pipe whose writing end only the `HeadWatch`
/// holds, and the drop closes that end and waits for the thread.
#[derive(Debug)]
pub struct HeadWatch {
    stop: Option<io::PipeWriter>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for HeadWatch {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl HeadWatch {
    /// Starts the watch; why it can't, when it can't (no doorbell socket,
    /// a ref that isn't in loose and packed files, no watch on this
    /// platform, or the watch refused): the watcher then reads the head
    /// only at the doorbell's rings. `warn` is given `msg.head_watch_off`
    /// if the watch stops later.
    pub fn start(
        files: HeadFiles,
        nudge: Nudge,
        warn: impl Fn(Diagnostic) + Send + 'static,
    ) -> Result<Self, String> {
        if nudge.path().is_none() {
            return Err("the stream's doorbell polls, so nothing can ring it".into());
        }
        let folders = files
            .folders()
            .ok_or("the head's ref files can't be read")?;
        let (stop_read, stop) = io::pipe().map_err(|e| e.to_string())?;
        let (mut watch, _) = arm(&folders, &stop_read, || files.folders())?;
        let ring = nudge.clone();
        let off = move |why: String| {
            warn(Diagnostic::warning(Code::MsgHeadWatchOff, why));
            nudge.send();
        };
        let thread = std::thread::Builder::new()
            .name("msg-watch-head".into())
            .spawn(move || {
                let mut failures = 0;
                loop {
                    match watch.next() {
                        Ok(Woke::Changed) => failures = 0,
                        // The `HeadWatch` was dropped: no one reads on.
                        Ok(Woke::Stopped) => return,
                        // An interrupted call, or a watch that broke: a few
                        // in a row end the watch, never a busy loop.
                        Err(e) => {
                            failures += 1;
                            if failures > 8 {
                                off(format!(
                                    "the graph head's watch stopped ({e}); the head is read \
                                     only when the doorbell rings"
                                ));
                                return;
                            }
                        }
                    }
                    // Watch the folders afresh before the ring, so the
                    // stream's read at the ring sees any move made while the
                    // watch re-armed. A path compare can't tell a folder
                    // removed and made again from the one watched, so every
                    // change re-arms (a few opens per move, no timer).
                    // Folders it can't read are as a failed re-arm: the head
                    // may have moved to folders it doesn't watch.
                    let rearmed = match files.folders() {
                        Some(now) => arm(&now, &stop_read, || files.folders()),
                        None => Err("the head's ref files can't be read".to_owned()),
                    };
                    match rearmed {
                        Ok((again, _)) => watch = again,
                        // Watching only the old folders would miss a move
                        // in the new ones: say so and end, as for a watch
                        // that broke.
                        Err(why) => {
                            off(format!(
                                "the graph head's watch couldn't follow its ref files \
                                 ({why}); the head is read only when the doorbell rings"
                            ));
                            return;
                        }
                    }
                    ring.send();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

/// The most times [`arm`] watches again because the head's folders moved
/// while it armed: a branch switched that often in one arming is a fault.
const ARM_TRIES: usize = 8;

/// Watches `folders` (and `stop`), then reads the head's folders again
/// (`now`) and, if they moved meanwhile (a switch of branch), watches those
/// instead, until a read after arming matches the watch. Returns the watch
/// and the folders it covers. Folders that `now` can't read after arming
/// are an error: a switch made before the watch armed could have moved
/// them. A folder removed between the read and the watch (git removes a
/// loose ref's emptied folder when it packs refs) is read again, as a
/// move: watching ends only when no read settles.
fn arm(
    folders: &[PathBuf],
    stop: &io::PipeReader,
    now: impl Fn() -> Option<Vec<PathBuf>>,
) -> Result<(os::Watch, Vec<PathBuf>), String> {
    let mut folders = folders.to_vec();
    for _ in 0..ARM_TRIES {
        let watch = match os::Watch::new(&folders, stop) {
            Ok(watch) => watch,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                folders = now().ok_or("the head's ref files can't be read")?;
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        match now() {
            Some(moved) if moved != folders => folders = moved,
            Some(_) => return Ok((watch, folders)),
            None => return Err("the head's ref files can't be read after arming".into()),
        }
    }
    Err(format!(
        "the head's folders moved on each of {ARM_TRIES} tries to watch them"
    ))
}

/// The operating system's folder watch: [`Watch::next`] blocks, with no
/// timeout, until an entry of a watched folder changes, or the stop
/// pipe's writing end is closed.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
))]
mod os {
    use std::io;
    use std::os::fd::{AsRawFd, RawFd};
    use std::path::PathBuf;

    use kqueue::{EventData, EventFilter, FilterFlag, Ident, Watcher};

    use super::Woke;

    pub(super) struct Watch {
        watcher: Watcher,
        stop: RawFd,
    }

    impl Watch {
        pub(super) fn new(folders: &[PathBuf], stop: &io::PipeReader) -> io::Result<Self> {
            let mut watcher = Watcher::new()?;
            for folder in folders {
                watcher.add_filename(
                    folder,
                    EventFilter::EVFILT_VNODE,
                    FilterFlag::NOTE_WRITE
                        | FilterFlag::NOTE_DELETE
                        | FilterFlag::NOTE_RENAME
                        | FilterFlag::NOTE_REVOKE,
                )?;
            }
            // The stop pipe is read-ready once its writing end closes.
            let stop = stop.as_raw_fd();
            watcher.add_fd(stop, EventFilter::EVFILT_READ, FilterFlag::empty())?;
            watcher.watch()?;
            Ok(Self { watcher, stop })
        }

        pub(super) fn next(&mut self) -> io::Result<Woke> {
            match self.watcher.poll_forever(None) {
                Some(event) => match (event.ident, event.data) {
                    (Ident::Fd(fd), _) if fd == self.stop => Ok(Woke::Stopped),
                    (_, EventData::Error(e)) => Err(e),
                    _ => Ok(Woke::Changed),
                },
                None => Err(io::Error::other("the watch isn't started")),
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod os {
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::PathBuf;

    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

    use super::Woke;

    pub(super) struct Watch {
        fd: OwnedFd,
        stop: OwnedFd,
        buf: Vec<MaybeUninit<u8>>,
    }

    impl Watch {
        pub(super) fn new(folders: &[PathBuf], stop: &io::PipeReader) -> io::Result<Self> {
            let fd = inotify::init(CreateFlags::CLOEXEC)?;
            for folder in folders {
                inotify::add_watch(
                    &fd,
                    folder.as_path(),
                    WatchFlags::CREATE
                        | WatchFlags::DELETE
                        | WatchFlags::MOVED_FROM
                        | WatchFlags::MOVED_TO
                        | WatchFlags::DELETE_SELF
                        | WatchFlags::MOVE_SELF
                        | WatchFlags::ONLYDIR,
                )?;
            }
            Ok(Self {
                fd,
                stop: stop.as_fd().try_clone_to_owned()?,
                buf: vec![MaybeUninit::uninit(); 4096],
            })
        }

        pub(super) fn next(&mut self) -> io::Result<Woke> {
            // Blocks with no timeout until the watch or the stop pipe is
            // readable (the pipe once its writing end closes).
            let mut fds = [
                PollFd::new(&self.fd, PollFlags::IN),
                PollFd::new(&self.stop, PollFlags::IN),
            ];
            poll(&mut fds, None)?;
            if !fds[1].revents().is_empty() {
                return Ok(Woke::Stopped);
            }
            // Readable, so the read doesn't block. The other events it
            // took are dropped; one change is all the watcher needs.
            let mut reader = inotify::Reader::new(&self.fd, &mut self.buf);
            reader
                .next()
                .map(|_| Woke::Changed)
                .map_err(io::Error::from)
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "linux",
    target_os = "android"
)))]
mod os {
    use std::io;
    use std::path::PathBuf;

    use super::Woke;

    pub(super) struct Watch;

    impl Watch {
        pub(super) fn new(_: &[PathBuf], _: &io::PipeReader) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no folder watch on this platform",
            ))
        }

        pub(super) fn next(&mut self) -> io::Result<Woke> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no folder watch on this platform",
            ))
        }
    }
}

/// What woke a folder watch.
enum Woke {
    /// An entry of a watched folder changed.
    Changed,
    /// The [`HeadWatch`] was dropped.
    Stopped,
}

#[cfg(unix)]
fn inode(m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}

#[cfg(not(unix))]
fn inode(_: &std::fs::Metadata) -> u64 {
    0
}

/// A head read that runs `read` (git) only when the ref's files changed
/// since its last read and otherwise answers what that read found. The
/// stamp is taken before the read, so a move during it is seen at the
/// next wake. A read that fails is never kept.
#[derive(Debug)]
pub struct GatedHead<R> {
    files: Option<HeadFiles>,
    read: R,
    last: Option<(Vec<FileStamp>, Option<String>)>,
}

impl<R: FnMut() -> HeadRead> GatedHead<R> {
    pub fn new(files: Option<HeadFiles>, read: R) -> Self {
        Self {
            files,
            read,
            last: None,
        }
    }

    pub fn read(&mut self) -> HeadRead {
        let stamp = self.files.as_ref().and_then(HeadFiles::stamp);
        if let (Some(now), Some((was, head))) = (&stamp, &self.last)
            && now == was
        {
            return Ok(head.clone());
        }
        self.last = None;
        let head = (self.read)()?;
        if let Some(stamp) = stamp {
            self.last = Some((stamp, head.clone()));
        }
        Ok(head)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord_sqlite::wake::{Waiter, Woke};
    use std::time::{Duration, Instant};

    /// A throwaway repository for the gated head read, with git's own
    /// config kept out.
    struct GitRepo(PathBuf);
    impl GitRepo {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-watch-head-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir(&dir).unwrap();
            let repo = Self(std::fs::canonicalize(dir).unwrap());
            repo.git(&repo.0, &["init", "-q", "-b", "main"]);
            repo.commit(&repo.0, "one");
            repo
        }
        fn git(&self, at: &Path, args: &[&str]) -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(at)
                .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }
        fn commit(&self, at: &Path, msg: &str) -> String {
            self.git(at, &["commit", "-q", "--allow-empty", "-m", msg]);
            self.git(at, &["rev-parse", "HEAD"])
        }
    }
    impl Drop for GitRepo {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// A gated read of `refname` at `top` that counts its git reads.
    fn counted(
        top: &Path,
        refname: &str,
        reads: &std::cell::Cell<u32>,
    ) -> GatedHead<impl FnMut() -> HeadRead> {
        let (top, name) = (top.to_path_buf(), refname.to_owned());
        let files = HeadFiles::of(&top, &name);
        assert!(files.is_some(), "{refname} is gated");
        GatedHead::new(files, move || {
            reads.set(reads.get() + 1);
            read_head(&top, &name)
        })
    }

    /// WATCHHEAD R1: an idle head is read with git once, however often
    /// it's asked. The next ask sees both commits and branch switches.
    #[test]
    fn a_gated_head_reads_git_only_when_its_ref_files_change() {
        let repo = GitRepo::new();
        let reads = std::cell::Cell::new(0);
        let mut head = counted(&repo.0, "HEAD", &reads);
        let one = repo.git(&repo.0, &["rev-parse", "HEAD"]);
        for _ in 0..30 {
            assert_eq!(head.read().unwrap(), Some(one.clone()));
        }
        assert_eq!(reads.get(), 1);
        let two = repo.commit(&repo.0, "two");
        assert_eq!(head.read().unwrap(), Some(two.clone()));
        assert_eq!(head.read().unwrap(), Some(two.clone()));
        assert_eq!(reads.get(), 2);
        // A switch to another branch at another commit.
        repo.git(&repo.0, &["switch", "-q", "-c", "side", &one]);
        assert_eq!(head.read().unwrap(), Some(one.clone()));
        assert_eq!(reads.get(), 3);
    }

    /// WATCHHEAD R2: packed refs, a detached HEAD, a full ref name (the
    /// graph ref in ref mode) and a linked worktree's HEAD.
    #[test]
    fn a_gated_head_follows_packed_detached_named_and_worktree_refs() {
        let repo = GitRepo::new();
        // Packed: packing moves the ref without changing it; a commit
        // after it writes a loose ref again.
        let reads = std::cell::Cell::new(0);
        let mut head = counted(&repo.0, "HEAD", &reads);
        let one = head.read().unwrap();
        repo.git(&repo.0, &["pack-refs", "--all"]);
        assert!(!repo.0.join(".git/refs/heads/main").exists());
        assert_eq!(head.read().unwrap(), one);
        assert_eq!(head.read().unwrap(), one);
        let two = repo.commit(&repo.0, "two");
        assert_eq!(head.read().unwrap(), Some(two.clone()));
        assert_eq!(reads.get(), 3);
        // A ref changed only in packed-refs (as a fetch or gc can leave
        // it) is seen too.
        repo.git(&repo.0, &["pack-refs", "--all"]);
        assert_eq!(head.read().unwrap(), Some(two.clone()));
        let packed = repo.0.join(".git/packed-refs");
        let text = std::fs::read_to_string(&packed).unwrap();
        let first = one.clone().unwrap();
        // Written as git writes it, a new file renamed over the old: an
        // in-place rewrite of the same size can keep every stamp git's own
        // writes change (within one tick of a coarse file clock, as on Linux).
        let replace = |content: &str| {
            let lock = repo.0.join(".git/packed-refs.lock");
            std::fs::write(&lock, content).unwrap();
            std::fs::rename(&lock, &packed).unwrap();
        };
        replace(&text.replace(&two, &first));
        assert_eq!(head.read().unwrap(), Some(first.clone()));
        replace(&text);
        assert_eq!(head.read().unwrap(), Some(two.clone()));
        // Detached: HEAD names a commit itself.
        repo.git(&repo.0, &["switch", "-q", "--detach", &first]);
        assert_eq!(head.read().unwrap(), Some(first.clone()));
        let three = repo.commit(&repo.0, "three");
        assert_eq!(head.read().unwrap(), Some(three.clone()));
        let before = reads.get();
        assert_eq!(head.read().unwrap(), Some(three));
        assert_eq!(reads.get(), before);
        // A full ref name: made, moved and deleted.
        let reads = std::cell::Cell::new(0);
        let mut named = counted(&repo.0, "refs/mdkg/graph", &reads);
        assert_eq!(named.read().unwrap(), None);
        assert_eq!(named.read().unwrap(), None);
        repo.git(&repo.0, &["update-ref", "refs/mdkg/graph", &first]);
        assert_eq!(named.read().unwrap(), Some(first.clone()));
        repo.git(&repo.0, &["update-ref", "refs/mdkg/graph", &two]);
        assert_eq!(named.read().unwrap(), Some(two.clone()));
        repo.git(&repo.0, &["update-ref", "-d", "refs/mdkg/graph"]);
        assert_eq!(named.read().unwrap(), None);
        assert_eq!(reads.get(), 4);
        // A linked worktree: its own HEAD, on its own branch; a commit in
        // the main worktree on another branch isn't its move.
        let linked = repo.0.join("linked");
        repo.git(
            &repo.0,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "lane",
                linked.to_str().unwrap(),
                &first,
            ],
        );
        let linked = std::fs::canonicalize(linked).unwrap();
        let reads = std::cell::Cell::new(0);
        let mut there = counted(&linked, "HEAD", &reads);
        assert_eq!(there.read().unwrap(), Some(first.clone()));
        repo.git(&repo.0, &["switch", "-q", "main"]);
        repo.commit(&repo.0, "on main");
        assert_eq!(there.read().unwrap(), Some(first));
        let four = repo.commit(&linked, "on the lane");
        assert_eq!(there.read().unwrap(), Some(four.clone()));
        assert_eq!(there.read().unwrap(), Some(four));
        assert_eq!(reads.get(), 2);
    }

    /// A symbolic ref that leads to another (Terra's review of the head
    /// gate, F1): `HEAD` names `refs/heads/alias`, which names
    /// `refs/heads/main`, so a commit moves only main's file, and the
    /// gate sees it at the next ask. A symbolic graph ref the same; a
    /// chain deeper than git follows reads with git every time.
    #[test]
    fn a_gated_head_follows_a_chain_of_symbolic_refs() {
        let repo = GitRepo::new();
        let one = repo.git(&repo.0, &["rev-parse", "HEAD"]);
        repo.git(
            &repo.0,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
        );
        repo.git(&repo.0, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
        let reads = std::cell::Cell::new(0);
        let mut head = counted(&repo.0, "HEAD", &reads);
        assert_eq!(head.read().unwrap(), Some(one.clone()));
        assert_eq!(head.read().unwrap(), Some(one.clone()));
        assert_eq!(reads.get(), 1);
        repo.git(&repo.0, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let two = repo.git(&repo.0, &["rev-parse", "refs/heads/main"]);
        assert_ne!(two, one);
        assert_eq!(head.read().unwrap(), Some(two.clone()));
        assert_eq!(reads.get(), 2);
        // Moved and moved back by another name between two asks.
        repo.git(&repo.0, &["update-ref", "refs/heads/main", &one]);
        assert_eq!(head.read().unwrap(), Some(one.clone()));
        assert_eq!(reads.get(), 3);
        // A symbolic graph ref.
        repo.git(
            &repo.0,
            &["symbolic-ref", "refs/mdkg/graph", "refs/heads/main"],
        );
        let reads = std::cell::Cell::new(0);
        let mut named = counted(&repo.0, "refs/mdkg/graph", &reads);
        assert_eq!(named.read().unwrap(), Some(one.clone()));
        repo.git(&repo.0, &["update-ref", "refs/heads/main", &two]);
        assert_eq!(named.read().unwrap(), Some(two.clone()));
        assert_eq!(named.read().unwrap(), Some(two));
        assert_eq!(reads.get(), 2);
        // Deeper than git follows: no stamp, so every ask reads.
        let mut name = "refs/heads/main".to_owned();
        for i in 0..=SYMREF_DEPTH {
            let link = format!("refs/heads/link{i}");
            repo.git(&repo.0, &["symbolic-ref", &link, &name]);
            name = link;
        }
        let files = HeadFiles::of(&repo.0, &name).unwrap();
        assert!(files.stamp().is_none());
        assert!(
            HeadFiles::of(&repo.0, "refs/heads/link0")
                .unwrap()
                .stamp()
                .is_some()
        );
    }

    /// No gate where the files can't say: a name that isn't `HEAD` or a
    /// full ref, or refs kept in a reftable, where every ask reads with
    /// git and so sees each move of the branch and of a full ref.
    #[test]
    fn an_unknown_ref_layout_reads_with_git_every_time() {
        let repo = GitRepo::new();
        assert!(HeadFiles::of(&repo.0, "main").is_none());
        // A real reftable repository, where git has the format (2.45 and
        // later; this project supports older ones).
        let table = GitRepo::new();
        std::fs::remove_dir_all(table.0.join(".git")).unwrap();
        let made = std::process::Command::new("git")
            .arg("-C")
            .arg(&table.0)
            .args(["init", "-q", "-b", "main", "--ref-format=reftable"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        if !made.status.success() {
            return; // git before 2.45
        }
        assert!(table.0.join(".git/reftable").is_dir());
        let one = table.commit(&table.0, "one");
        assert!(HeadFiles::of(&table.0, "HEAD").is_none());
        assert!(HeadFiles::of(&table.0, "refs/mdkg/graph").is_none());
        let reads = std::cell::Cell::new(0);
        let top = table.0.clone();
        let mut head = GatedHead::new(None, || {
            reads.set(reads.get() + 1);
            read_head(&top, "HEAD")
        });
        assert_eq!(head.read().unwrap(), Some(one.clone()));
        assert_eq!(head.read().unwrap(), Some(one.clone()));
        let two = table.commit(&table.0, "two");
        assert_eq!(head.read().unwrap(), Some(two.clone()));
        assert_eq!(reads.get(), 3);
        let mut named = GatedHead::new(None, || read_head(&top, "refs/mdkg/graph"));
        assert_eq!(named.read().unwrap(), None);
        table.git(&table.0, &["update-ref", "refs/mdkg/graph", &one]);
        assert_eq!(named.read().unwrap(), Some(one));
        table.git(&table.0, &["update-ref", "refs/mdkg/graph", &two]);
        assert_eq!(named.read().unwrap(), Some(two));
    }

    /// MSGWATCHIDLE R2: the head's folder watch rings the stream's own
    /// doorbell when a ref moves, with no timer: a commit on the branch, a
    /// switch to a branch in a folder that didn't exist, and then a move
    /// of that branch alone: its ref written as git writes one (a lock file
    /// renamed into place) and nothing else, so only its new folder, which
    /// the watch took up after the switch, changes. (`git update-ref`
    /// writes in the git folder too, which would ring anyway.)
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_head_watch_rings_when_the_ref_moves_and_follows_a_switch() {
        let repo = GitRepo::new();
        let fixture = Fixture::new();
        let files = HeadFiles::of(&repo.0, "HEAD").expect("loose refs");
        let folders = files.folders().expect("folders");
        assert!(folders.contains(&repo.0.join(".git")), "{folders:?}");
        assert!(
            folders.contains(&repo.0.join(".git/refs/heads")),
            "{folders:?}"
        );
        let mut bell = Waiter::arm(&fixture.0.join("coord.sqlite"));
        let _watch = HeadWatch::start(files, bell.nudge(), |_| {}).expect("the watch arms");
        // Rings until `quiet` passes with none.
        let drain = |bell: &mut Waiter| {
            while bell.wait(Instant::now() + Duration::from_millis(300), None) == Woke::Rung {}
        };
        let rung = |bell: &mut Waiter, what: &str| {
            assert_eq!(
                bell.wait(Instant::now() + Duration::from_secs(20), None),
                Woke::Rung,
                "{what}"
            );
        };
        drain(&mut bell);
        let two = repo.commit(&repo.0, "two");
        rung(&mut bell, "a commit");
        drain(&mut bell);
        repo.git(&repo.0, &["checkout", "-q", "-b", "nested/branch"]);
        rung(&mut bell, "a switch");
        drain(&mut bell);
        let one = repo.git(&repo.0, &["rev-parse", "HEAD~1"]);
        assert_ne!(one, two);
        let nested = repo.0.join(".git/refs/heads/nested");
        std::fs::write(nested.join("branch.lock"), format!("{one}\n")).unwrap();
        std::fs::rename(nested.join("branch.lock"), nested.join("branch")).unwrap();
        rung(&mut bell, "a move in the new folder");
        assert_eq!(repo.git(&repo.0, &["rev-parse", "HEAD"]), one);
        // Packed with its loose folder removed, then made again under the
        // same name: the old watch was on the removed folder (review
        // 2026-11-15), so a move in the new one must still ring, twice.
        // (Whether the watch saw the folder missing in between is up to the
        // thread's timing; re-arming after every change covers both.)
        drain(&mut bell);
        repo.git(&repo.0, &["pack-refs", "--all", "--prune"]);
        if nested.exists() {
            std::fs::remove_dir(&nested).unwrap();
        }
        std::fs::create_dir(&nested).unwrap();
        rung(&mut bell, "refs packed, the folder made again");
        for (round, to) in [&two, &one].into_iter().enumerate() {
            drain(&mut bell);
            std::fs::write(nested.join("branch.lock"), format!("{to}\n")).unwrap();
            std::fs::rename(nested.join("branch.lock"), nested.join("branch")).unwrap();
            rung(&mut bell, &format!("move {round} in the folder made again"));
            assert_eq!(&repo.git(&repo.0, &["rev-parse", "HEAD"]), to);
        }
    }

    /// MSGWATCHIDLE R2 (review F1, F2): the watch covers the folders read
    /// after it armed, not before: folders that moved while it armed (a
    /// switch of branch) are watched again until a read matches; folders
    /// that never settle, or that can't be watched, are an error, which
    /// the stream reports as `msg.head_watch_off`, never a silent watch of
    /// the old folders.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_head_watch_arms_on_the_folders_read_after_arming() {
        let fixture = Fixture::new();
        let (stop, _writer) = io::pipe().unwrap();
        let old = vec![fixture.0.join("old")];
        let new = vec![fixture.0.join("new")];
        for folder in old.iter().chain(&new) {
            std::fs::create_dir(folder).unwrap();
        }
        // The first read after arming shows a switch; the second matches.
        let reads = std::cell::Cell::new(0);
        let (_, watched) = arm(&old, &stop, || {
            reads.set(reads.get() + 1);
            Some(new.clone())
        })
        .expect("arms");
        assert_eq!(watched, new);
        assert_eq!(reads.get(), 2);
        // Folders it can't read after arming (review 2026-11-15, F1).
        assert!(arm(&old, &stop, || None).is_err());
        // Folders that move on every read.
        let flip = std::cell::Cell::new(false);
        let moving = arm(&old, &stop, || {
            flip.set(!flip.get());
            Some(if flip.get() { new.clone() } else { old.clone() })
        });
        assert!(moving.is_err());
        // A folder the watch can't take (gone), as after a failed switch.
        let gone = vec![fixture.0.join("gone")];
        assert!(arm(&old, &stop, || Some(gone.clone())).is_err());
        // A folder removed between the read and the watch, as git's pack
        // of refs removes a loose ref's emptied folder: read again, it
        // names folders that are there, and the watch arms on those (the
        // race that once ended the watch and lost every later move).
        let (_, watched) = arm(&gone, &stop, || Some(new.clone())).expect("arms");
        assert_eq!(watched, new);
    }

    /// A dropped watch ends its thread, which a subscription relies on:
    /// a host that opens and drops watches keeps no thread or watch of
    /// theirs. The drop waits for the thread, so it returning is the proof.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_dropped_head_watch_ends_its_thread() {
        let repo = GitRepo::new();
        let fixture = Fixture::new();
        let bell = Waiter::arm(&fixture.0.join("coord.sqlite"));
        let files = HeadFiles::of(&repo.0, "HEAD").expect("loose refs");
        let watch = HeadWatch::start(files, bell.nudge(), |_| {}).expect("the watch arms");
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(watch);
            done.send(()).unwrap();
        });
        ended
            .recv_timeout(Duration::from_secs(20))
            .expect("the drop ends the watch's thread");
    }

    /// A temp folder with a store, whose doorbell a test arms.
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-head-watch-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir(&dir).unwrap();
            let fixture = Self(dir);
            drop(
                mdkg_coord_sqlite::Store::open_with(
                    &fixture.0.join("coord.sqlite"),
                    1000,
                    mdkg_coord_sqlite::Upgrade::Allow,
                )
                .unwrap(),
            );
            fixture
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }
}
