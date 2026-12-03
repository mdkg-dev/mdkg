//! The git process groups this process started and hasn't reaped, so a
//! SIGTERM or SIGINT can reach them before mdkg exits. A caller that
//! terminates mdkg and reports an unknown outcome must not see a Git
//! write land afterward.
//!
//! Every git starts in its own process group, so a signal sent to mdkg
//! never reaches it on its own. [`stop`] forwards the signal to each group,
//! waits up to [`TERM_GRACE`], kills what's left, and reaps every leader it
//! can. From the moment it starts, no new git starts, and a thread that
//! finishes its git doesn't go on: it waits for the process to end, so no
//! later step acts on a git that the stop cut short.

use std::io;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};

/// How long git's groups get to exit after the forwarded signal, before
/// they're killed.
pub const TERM_GRACE: Duration = Duration::from_secs(2);

/// How long a stop then waits for killed groups to be gone and reaped.
pub const KILL_GRACE: Duration = Duration::from_secs(1);

/// A started git: its group id (its own pid) and, while its owner holds
/// it, the child, so a stop can reap it.
struct Group {
    pid: u32,
    child: Weak<Mutex<Child>>,
}

struct Registry {
    groups: Vec<Group>,
    stopping: bool,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    groups: Vec::new(),
    stopping: false,
});

/// Every child this process has started through [`spawn`] or counted with
/// [`note_spawn`]: a supervisor's spawn-rate guard samples it.
static SPAWNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts a child this process starts some other way than [`spawn`], so
/// [`spawned`] counts every child, whatever starts it. When a parent
/// asked for a tally ([`TALLY_ENV`]), the child is added to it too.
pub fn note_spawn() {
    SPAWNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    SPAWNED_HERE.with(|n| n.set(n.get() + 1));
    add_to_parents_tally();
}

/// What a counted child is: a harness turn, an mdkg CLI call, or a git.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Harness,
    Cli,
    Git,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Harness, Kind::Cli, Kind::Git];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Harness => "harness",
            Kind::Cli => "mdkg_cli",
            Kind::Git => "git",
        }
    }

    /// The kind of a program [`spawn`] starts, by its file name: `git`, or
    /// an mdkg CLI (`mdkg`, `mdkg-next`, ...). A harness is counted where
    /// its turn starts it ([`count_start`]).
    pub fn of(program: &std::ffi::OsStr) -> Option<Kind> {
        let name = std::path::Path::new(program).file_name()?.to_str()?;
        if name == "git" {
            Some(Kind::Git)
        } else if name == "mdkg" || name.starts_with("mdkg-") {
            Some(Kind::Cli)
        } else {
            None
        }
    }
}

/// Starts by kind since this process began: attempts, then those that
/// started and those that couldn't.
static STARTS: [[std::sync::atomic::AtomicU64; 3]; 3] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 3] }; 3];

/// Counts one attempt to start a `kind` child, and whether it started.
/// Counters only: nothing is written, nothing more is started.
pub fn count_start(kind: Kind, started: bool) {
    let row = &STARTS[kind as usize];
    row[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    row[if started { 1 } else { 2 }].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// [`count_start`] for a program by its file name ([`Kind::of`]); any
/// other program isn't counted by kind.
pub fn count_program(program: &std::ffi::OsStr, started: bool) {
    if let Some(kind) = Kind::of(program) {
        count_start(kind, started);
    }
}

/// A kind's starts since this process began.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Starts {
    pub attempts: u64,
    pub started: u64,
    pub failed: u64,
}

pub fn starts(kind: Kind) -> Starts {
    let row = &STARTS[kind as usize];
    let get = |i: usize| row[i].load(std::sync::atomic::Ordering::Relaxed);
    Starts {
        attempts: get(0),
        started: get(1),
        failed: get(2),
    }
}

/// Names a file a parent counts its child's own children in: a child
/// that starts one through [`spawn`] or counts it with [`note_spawn`]
/// appends one byte to it. Set with [`tally`].
pub const TALLY_ENV: &str = "MDKG_SPAWN_TALLY";

fn add_to_parents_tally() {
    use std::io::Write as _;
    static FILE: std::sync::OnceLock<Option<std::fs::File>> = std::sync::OnceLock::new();
    let file = FILE.get_or_init(|| {
        let path = std::env::var_os(TALLY_ENV)?;
        // Never creates it: the parent did, and a stale name counts nowhere.
        std::fs::OpenOptions::new().append(true).open(path).ok()
    });
    if let Some(mut file) = file.as_ref() {
        file.write_all(b".").ok();
    }
}

/// This thread's tally file: removed when the thread ends.
struct Tally(std::path::PathBuf);

impl Drop for Tally {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

thread_local! {
    static SPAWNED_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TALLY: std::cell::OnceCell<Option<Tally>> = const { std::cell::OnceCell::new() };
    // None outside an in-process read, otherwise whether a launch was refused.
    static REFUSED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Run a synchronous read on this thread with the common child launcher
/// disabled. An attempted fallback fails the whole read, even if a lower
/// layer handled the refusal as a missing value. Nested reads pass any
/// refusal back to their enclosing read.
pub fn without_spawn<T>(read: impl FnOnce() -> T) -> io::Result<T> {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REFUSED.with(|state| {
                state.set(self.0.map(|prior| prior || state.get() == Some(true)));
            });
        }
    }
    let _restore = Restore(REFUSED.with(|state| state.replace(Some(false))));
    let answer = read();
    if REFUSED.with(|state| state.get() == Some(true)) {
        return Err(process_unavailable());
    }
    Ok(answer)
}

/// Whether a launch has been refused on this thread so far inside the
/// enclosing [`without_spawn`], even one a lower layer handled as a
/// missing value: a write in the read can then refuse before it commits.
/// `false` outside one.
pub fn refused() -> bool {
    REFUSED.with(|state| state.get() == Some(true))
}

fn process_unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "read requires a Git child process",
    )
}

fn this_threads_tally() -> Option<std::path::PathBuf> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    TALLY.with(|t| {
        t.get_or_init(|| {
            use std::os::unix::fs::OpenOptionsExt as _;
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mdkg-spawn-tally-{}-{n}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .ok()
                .map(|_| Tally(path))
        })
        .as_ref()
        .map(|t| t.0.clone())
    })
}

/// Asks `cmd`, an mdkg child this thread starts, to count the children
/// it starts in this thread's tally, so [`spawned_here`] counts them too.
/// Without a tally file (the temporary folder refused one), it does
/// nothing.
pub fn tally(cmd: &mut Command) -> &mut Command {
    if let Some(path) = this_threads_tally() {
        cmd.env(TALLY_ENV, path);
    }
    cmd
}

/// How many children this thread has started (see [`note_spawn`]), plus
/// the children those started that counted themselves in its [`tally`].
pub fn spawned_here() -> u64 {
    let own = SPAWNED_HERE.with(std::cell::Cell::get);
    let below = TALLY.with(|t| {
        t.get()
            .and_then(Option::as_ref)
            .and_then(|t| std::fs::metadata(&t.0).ok())
            .map_or(0, |m| m.len())
    });
    own + below
}

/// How many children this process has started (see [`note_spawn`]).
pub fn spawned() -> u64 {
    SPAWNED.load(std::sync::atomic::Ordering::Relaxed)
}

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Parks the calling thread for good: the process is stopping, and the
/// stop ends it.
fn park() -> ! {
    loop {
        std::thread::park();
    }
}

/// Starts `cmd` in a process group of its own and tracks the group until
/// [`Tracked`] is dropped, so a stop reaches it and everything it starts.
/// Every git mdkg runs outside [`crate::Git::run`] and
/// [`crate::ObjectReader`] starts here too. Once a stop has begun,
/// nothing starts: the calling thread waits for the process to end.
pub fn spawn(cmd: &mut Command) -> io::Result<Tracked> {
    use std::os::unix::process::CommandExt as _;
    if REFUSED.with(|state| {
        let restricted = state.get().is_some();
        if restricted {
            state.set(Some(true));
        }
        restricted
    }) {
        return Err(process_unavailable());
    }
    #[cfg(test)]
    if git_fixture_active() && Kind::of(cmd.get_program()) == Some(Kind::Git) {
        FIXTURE_BLOCKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        count_start(Kind::Git, false);
        return Err(io::Error::other("git is disabled by the fixture test"));
    }
    cmd.process_group(0);
    let mut registry = registry();
    if registry.stopping {
        drop(registry);
        park();
    }
    note_spawn();
    let child = cmd.spawn();
    count_program(cmd.get_program(), child.is_ok());
    let child = child?;
    let pid = child.id();
    let child = Arc::new(Mutex::new(child));
    registry.groups.push(Group {
        pid,
        child: Arc::downgrade(&child),
    });
    Ok(Tracked { pid, child })
}

#[cfg(test)]
type GitFixture = fn(&Command, Option<&[u8]>) -> io::Result<std::process::Output>;

#[cfg(test)]
static GIT_FIXTURE: std::sync::OnceLock<GitFixture> = std::sync::OnceLock::new();

#[cfg(test)]
static FIXTURE_BLOCKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Installs recorded Git transport replies in the isolated test process.
/// Git launch attempts still count and cannot start a child.
#[cfg(test)]
pub(crate) fn install_git_fixture(reply: GitFixture) {
    assert!(GIT_FIXTURE.set(reply).is_ok(), "fixture already installed");
}

#[cfg(test)]
pub(crate) fn fixture_blocked_git() -> u64 {
    FIXTURE_BLOCKED.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn git_fixture_active() -> bool {
    GIT_FIXTURE.get().is_some()
}

#[cfg(test)]
pub(crate) fn git_fixture_output(
    cmd: &Command,
    input: Option<&[u8]>,
) -> Option<io::Result<std::process::Output>> {
    let reply = GIT_FIXTURE.get()?;
    count_start(Kind::Git, false);
    Some(reply(cmd, input))
}

pub(crate) fn read_output(pipe: Option<Box<dyn io::Read + Send>>) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut out)?;
    }
    Ok(out)
}

/// A started git, tracked until dropped. Drop it only once the child is
/// reaped (or killed and waited for).
#[derive(Debug)]
pub struct Tracked {
    pid: u32,
    child: Arc<Mutex<Child>>,
}

impl Tracked {
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// The child, for its owner's waits and kills. A stop takes it only
    /// to reap it, which `Child` remembers, so either side sees the status.
    pub fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Kills the child's whole process group, which [`spawn`] made it lead,
    /// so what it started (a wrapper's descendants) goes with it. Reaping
    /// the child is still its owner's ([`Tracked::child`]).
    pub fn kill_group(&self) {
        if let Some(pid) = i32::try_from(self.pid).ok().and_then(Pid::from_raw) {
            kill_process_group(pid, Signal::KILL).ok();
        }
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let mut registry = registry();
        registry.groups.retain(|g| g.pid != self.pid);
        if registry.stopping {
            drop(registry);
            park();
        }
    }
}

/// Whether a stop has begun.
pub fn stopping() -> bool {
    registry().stopping
}

/// The signal [`stop`] forwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forward {
    Term,
    Int,
}

/// Forwards `signal` to every git group this process started, waits up to
/// [`TERM_GRACE`] for them to exit, kills the rest, and waits up to
/// [`KILL_GRACE`] more for them to be gone, reaping each leader whose
/// owner holds it. From the call on, no git starts and no thread returns
/// from one. The caller then ends the process.
pub fn stop(signal: Forward) {
    let signal = match signal {
        Forward::Term => Signal::TERM,
        Forward::Int => Signal::INT,
    };
    let groups: Vec<(u32, Weak<Mutex<Child>>)> = {
        let mut registry = registry();
        registry.stopping = true;
        registry
            .groups
            .iter()
            .map(|g| (g.pid, g.child.clone()))
            .collect()
    };
    let mut live: Vec<_> = groups
        .into_iter()
        .filter_map(|(pid, child)| Some((Pid::from_raw(i32::try_from(pid).ok()?)?, child)))
        .collect();
    for (pid, _) in &live {
        kill_process_group(*pid, signal).ok();
    }
    wait_gone(&mut live, TERM_GRACE);
    for (pid, _) in &live {
        kill_process_group(*pid, Signal::KILL).ok();
    }
    wait_gone(&mut live, KILL_GRACE);
}

/// Waits until every group in `live` is gone, or `grace` passes, keeping
/// in `live` only those still there.
fn wait_gone(live: &mut Vec<(Pid, Weak<Mutex<Child>>)>, grace: Duration) {
    let deadline = Instant::now() + grace;
    loop {
        live.retain(|(pid, child)| {
            // Reap the leader if its owner isn't holding it right now:
            // a zombie still counts as a member of its group.
            if let Some(child) = child.upgrade()
                && let Ok(mut child) = child.try_lock()
            {
                child.try_wait().ok();
            }
            test_kill_process_group(*pid).is_ok()
        });
        if live.is_empty() || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// [`Command::output`] through [`spawn`]: stdin closed, both outputs
/// collected, waited for to the end with no time limit of its own (for a
/// short command; a long one wants [`crate::Git::run`]'s bound).
pub fn output(cmd: &mut Command) -> io::Result<std::process::Output> {
    use std::io::Read as _;
    use std::process::Stdio;
    let child = spawn(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let (out, err) = {
        let mut c = child.child();
        (c.stdout.take(), c.stderr.take())
    };
    let read = |pipe: Option<Box<dyn io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut buf).map(|_| buf)
            } else {
                Ok(buf)
            }
        })
    };
    let stdout = read(out.map(|p| Box::new(p) as Box<dyn io::Read + Send>));
    let stderr = read(err.map(|p| Box::new(p) as Box<dyn io::Read + Send>));
    let status = loop {
        let waited = child.child().try_wait()?;
        if let Some(status) = waited {
            break status;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let joined = |h: std::thread::JoinHandle<io::Result<Vec<u8>>>| {
        h.join()
            .unwrap_or_else(|_| Err(io::Error::other("output reader panicked")))
    };
    Ok(std::process::Output {
        status,
        stdout: joined(stdout)?,
        stderr: joined(stderr)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_are_counted_by_kind_with_their_outcome() {
        use std::ffi::OsStr;
        assert_eq!(Kind::of(OsStr::new("/usr/bin/git")), Some(Kind::Git));
        assert_eq!(Kind::of(OsStr::new("mdkg-next")), Some(Kind::Cli));
        assert_eq!(
            Kind::of(OsStr::new("/x/target/debug/mdkg")),
            Some(Kind::Cli)
        );
        assert_eq!(Kind::of(OsStr::new("/bin/sh")), None);
        assert_eq!(Kind::of(OsStr::new("mdkgx")), None);
        // Other tests count too: compare deltas, each at least.
        let git = starts(Kind::Git);
        let tracked = spawn(Command::new("git").arg("--version")).expect("git starts");
        tracked.child().wait().expect("git ends");
        let missing = spawn(&mut Command::new("/nonexistent/dir/git"));
        assert!(missing.is_err());
        let after = starts(Kind::Git);
        assert!(after.attempts >= git.attempts + 2);
        assert!(after.started > git.started);
        assert!(after.failed > git.failed);
        let harness = starts(Kind::Harness);
        count_start(Kind::Harness, false);
        assert!(starts(Kind::Harness).failed > harness.failed);
    }

    #[test]
    fn a_childs_own_children_count_in_its_parents_tally() {
        // A thread of its own: the tally and the count are per thread.
        std::thread::spawn(|| {
            let before = spawned_here();
            let mut cmd = Command::new("/bin/sh");
            tally(&mut cmd);
            let path = std::path::PathBuf::from(
                cmd.get_envs()
                    .find(|(k, _)| *k == TALLY_ENV)
                    .and_then(|(_, v)| v)
                    .expect("the tally is passed on"),
            );
            // The child appends three, as an mdkg child would for three
            // children of its own.
            let status = cmd
                .arg("-c")
                .arg("printf ... >> \"$MDKG_SPAWN_TALLY\"")
                .status()
                .expect("sh");
            assert!(status.success());
            assert_eq!(spawned_here(), before + 3);
            path
        })
        .join()
        .map(|path| assert!(!path.exists(), "removed with its thread"))
        .expect("thread");
    }
}
