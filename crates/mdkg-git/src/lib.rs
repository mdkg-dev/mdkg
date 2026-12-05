//! Hardened Git commands, trusted worktrees and bounded subprocess I/O.
//!
//! Shared by the index and coordinator without opening coordinator state.
//! Request trust and cached checkout/executable identities live here once
//! per process, including callers using the coordinator's compatibility API.

use std::fs;
use std::io::{self, Read, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

mod cat_file;
pub mod children;

use cat_file::CatFile;

#[cfg(test)]
extern crate self as mdkg_git;
pub mod commit;
pub mod config;
mod config_files;
pub mod discover;
#[cfg(test)]
#[path = "../tests/gitparity/suite.rs"]
mod gitparity;
pub mod hand_edits;
pub mod history;
mod hooks;
mod lockfile;
pub mod merge;
mod objects;
pub mod plumbing;
pub mod probe;
pub mod refs;
pub mod source;
mod status;
mod tracking;

use config_files::{config_env, config_files, is_device, racy};
use hooks::config_hooks;
pub use hooks::{ConfigDeps, EnvOverlay, HOOK_KEYS, Unkept, hook_names, read_with_deps};
pub use refs::{
    FileKind, TreeFile, check_ref_format, commit_of, head, no_commits, ref_exists, rev_verify,
    subtree, symbolic_ref, tree_entry_kind, tree_files,
};
pub use status::{Budget, Conversion, Layout, Limit, Refusal};
pub use status::{Place, Tracked, committed, tracked, walk, working};
pub use tracking::{branch_tracked, branch_tracked_in_process};

fn failure(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

/// The supported floor: global `--attr-source` arrived in Git 2.41.
pub const MIN_VERSION: (u64, u64, u64) = (2, 41, 0);

pub fn minimum_version() -> String {
    format!("{}.{}.{}", MIN_VERSION.0, MIN_VERSION.1, MIN_VERSION.2)
}

pub fn upgrade_hint() -> String {
    format!(
        "install Git {} or later and put it first on PATH; on macOS use \
         `brew install git` (or `brew upgrade git`) and add `$(brew --prefix git)/bin` to PATH",
        minimum_version()
    )
}

/// Inherited variables that would point git somewhere else or change what
/// it reads or runs: cleared for every command (the MCP server and the
/// launcher run this code unsandboxed while agents edit the checkouts).
const CLEARED: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_ATTR_SOURCE",
    "GIT_EXTERNAL_DIFF",
    "GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE",
    "GIT_DIFF_OPTS",
    "GIT_QUARANTINE_PATH",
    "GIT_EXEC_PATH",
];

/// How long one git command may run: a FIFO planted in the object store or
/// as HEAD must not hang the server. `$MDKG_GIT_TIMEOUT_MS` (tests).
fn time_limit() -> Duration {
    let ms = std::env::var("MDKG_GIT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(120_000);
    Duration::from_millis(ms)
}

/// The empty tree of each object format: attributes are read from it, so
/// no `.gitattributes` a checkout holds names a filter or merge driver.
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

/// A worktree [`check_worktree`] trusted. Every later command for it runs
/// with these folders named outright, so nothing re-reads its `.git`, which
/// an agent could swap between commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// The worktree's top folder.
    pub top: PathBuf,
    /// Its own git folder: the common dir, or `<common>/worktrees/<name>`.
    pub git_dir: PathBuf,
    /// The repository's common git folder.
    pub common: PathBuf,
    empty_tree: &'static str,
    /// Whether `$MDKG_TRUSTED_COMMON_DIR` pinned the repository (the
    /// launcher, the MCP server).
    pinned: bool,
    /// The top folder's (device, inode) when it was checked.
    top_id: (u64, u64),
}

/// Pins supplied by the caller. A shared daemon's environment is not the
/// trust context of an individual hook. An empty context discovers and checks
/// the real worktree; it does not skip the structural checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeTrust {
    pub common: Option<PathBuf>,
    pub worktree: Option<PathBuf>,
}

thread_local! {
    // Synchronous request scope only: never inherited by another thread or
    // left installed after an unwind. No process environment is changed.
    static REQUEST_TRUST: std::cell::RefCell<Option<WorktreeTrust>> = const { std::cell::RefCell::new(None) };
    // Some(None) deliberately ignores the process's override. None is
    // outside a request, where the existing CLI default still applies.
    static REQUEST_MAIN_REF: std::cell::RefCell<Option<Option<String>>> = const { std::cell::RefCell::new(None) };
    // Some(_) is the request's own answer; None is outside a request,
    // where the process environment still applies.
    static REQUEST_DISCOVERY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The variables git honours when it finds a repository, which in-process
/// discovery leaves to git when any is set.
const DISCOVERY_VARS: [&str; 3] = [
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_TEST_ASSUME_DIFFERENT_OWNER",
];

/// Whether this process's environment sets a variable that changes how
/// git finds a repository (`GIT_CEILING_DIRECTORIES` and the like): what
/// an interface running as its user captures for its calls.
pub fn process_discovery_overridden() -> bool {
    DISCOVERY_VARS
        .iter()
        .any(|var| std::env::var_os(var).is_some())
}

/// Whether repository discovery is left to git: the request's own answer
/// ([`with_discovery_overridden`]); outside a request, this process's
/// environment.
pub fn discovery_overridden() -> bool {
    REQUEST_DISCOVERY
        .with(std::cell::Cell::get)
        .unwrap_or_else(process_discovery_overridden)
}

/// Supply the interface's discovery answer for one synchronous operation:
/// no environment is read for it in this scope. Nested scopes and unwinds
/// restore their parent.
pub fn with_discovery_overridden<T>(overridden: bool, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST_DISCOVERY.with(|value| value.set(self.0));
        }
    }
    let _restore = Restore(REQUEST_DISCOVERY.with(|value| value.replace(Some(overridden))));
    f()
}

/// The variable naming the branch an mdkg process treats as main, over
/// `mdkg.mainRef` ([`main_ref_override`]).
pub const MAIN_REF_ENV: &str = "MDKG_MAIN_REF";

/// The variable naming the git common dir every mdkg process a launcher
/// starts must use ([`WorktreeTrust`]).
pub const TRUSTED_COMMON_DIR_ENV: &str = "MDKG_TRUSTED_COMMON_DIR";

/// The variable naming the worktree every mdkg process a launcher starts
/// must find its root in ([`WorktreeTrust`]).
pub const TRUSTED_WORKTREE_ENV: &str = "MDKG_TRUSTED_WORKTREE";

/// The main-ref override supplied for this request; outside a request,
/// the invoking CLI's environment. A scoped `None` uses configured main.
pub fn main_ref_override() -> Option<String> {
    REQUEST_MAIN_REF
        .with(|value| value.borrow().clone())
        .unwrap_or_else(|| std::env::var(MAIN_REF_ENV).ok())
}

/// Supply the interface's main-ref input for one synchronous operation.
/// No environment is read in this scope, including when the explicit
/// input is absent. Nested scopes and unwinds restore their parent.
pub fn with_main_ref<T>(main_ref: Option<&str>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Option<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST_MAIN_REF.with(|value| *value.borrow_mut() = self.0.take());
        }
    }
    let _restore =
        Restore(REQUEST_MAIN_REF.with(|value| value.replace(Some(main_ref.map(str::to_owned)))));
    f()
}

impl WorktreeTrust {
    /// CLI/MCP default, unless this synchronous request supplied its context.
    pub fn current() -> Self {
        REQUEST_TRUST
            .with(|t| t.borrow().clone())
            .unwrap_or_else(|| Self {
                common: std::env::var_os(TRUSTED_COMMON_DIR_ENV).map(PathBuf::from),
                worktree: std::env::var_os(TRUSTED_WORKTREE_ENV).map(PathBuf::from),
            })
    }

    /// Carry the same context to a delegated mdkg/lease-authority process.
    /// In particular, remove stale daemon pins from a discovery request.
    pub fn apply_to(&self, command: &mut Command) {
        for (name, pin) in [
            (TRUSTED_COMMON_DIR_ENV, &self.common),
            (TRUSTED_WORKTREE_ENV, &self.worktree),
        ] {
            match pin {
                Some(pin) => command.env(name, pin),
                None => command.env_remove(name),
            };
        }
    }
}

/// Supply explicit trust for one synchronous operation and every nested
/// repository/store/Git read on this thread. This scope must surround use of
/// the repository, not merely its constructor. Async/spawned work must carry
/// a cloned context explicitly. Nested scopes restore their parent on exit.
pub fn with_worktree_trust<T>(trust: &WorktreeTrust, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<WorktreeTrust>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST_TRUST.with(|t| *t.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(REQUEST_TRUST.with(|t| t.replace(Some(trust.clone()))));
    f()
}

/// Checked folders and the worktree each is in, isolated by trust context.
static CHECKOUTS: Mutex<Vec<(PathBuf, WorktreeTrust, Checkout)>> = Mutex::new(Vec::new());

/// A top folder bound by [`with_checkout`], with the check commands there
/// use; `None` once a fresh check of it, or of a folder inside it, failed
/// or placed it in another worktree. Reads of the top then check it
/// fresh, not through the shared cache, until a passing check whose top is
/// the bound top binds it again.
type Binding = (WorktreeTrust, PathBuf, Option<Checkout>);

thread_local! {
    /// Checks bound to this thread by [`with_checkout`], innermost last.
    static BOUND: std::cell::RefCell<Vec<Binding>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` with every git command and object reader opened on this
/// thread for `checkout.top` using exactly this check, not whatever
/// the shared cache holds for that folder by then: another thread's check
/// can replace that entry between this thread's check and its read.
/// Bound for this trust context only; other folders, and other threads,
/// go through the cache as before. Nested scopes restore their parent on
/// exit.
///
/// The binding matches `checkout.top` exactly, so the reads in `f` must
/// name that folder. While it holds:
/// - if that path now leads somewhere else (it was replaced by a link),
///   git commands, object readers and [`common_dir`] naming it are refused
///   rather than run wherever it leads now;
/// - if it is gone, reads still use the bound check: git commands fail,
///   having no folder to run in, while [`common_dir`] returns the bound
///   common dir, and [`worktrees`] and [`main_ref`] read that common dir
///   and the environment as they are now.
///
/// A worktree check on this thread ([`check_worktree`], and the one inside
/// [`ready_to_write`]) updates the binding, comparing resolved paths:
/// - a passing check whose top is the bound top replaces the binding;
/// - a check of the top or a folder inside it that fails, or that places
///   the top in an enclosing worktree, ends it;
/// - any other check leaves it, including a failing check of a path that
///   now resolves outside the top. If the top itself now leads there,
///   reads naming it are refused, as above.
///
/// A refusal that comes after the check passed, such as [`ready_to_write`]
/// rejecting a branch name, leaves the replaced binding. Once a binding has
/// ended, reads of the top check fresh each time, not through the shared
/// cache, and are no longer refused for a link; a later passing check
/// whose top is the bound top binds it again.
pub fn with_checkout<T>(checkout: &Checkout, f: impl FnOnce() -> T) -> T {
    struct Unbind;
    impl Drop for Unbind {
        fn drop(&mut self) {
            BOUND.with(|b| b.borrow_mut().pop());
        }
    }
    BOUND.with(|b| {
        b.borrow_mut().push((
            WorktreeTrust::current(),
            checkout.top.clone(),
            Some(checkout.clone()),
        ))
    });
    let _unbind = Unbind;
    f()
}

/// The trusted worktree `dir` is in, checking it the first time.
fn checkout_for(dir: &Path) -> io::Result<Checkout> {
    let trust = WorktreeTrust::current();
    match bound_checkout(dir, &trust) {
        Some(Ok(Some(checkout))) => Ok(checkout),
        Some(Err(e)) => Err(e),
        // Ended by a fresh check: not the shared cache, which another
        // thread may have refilled with an older answer.
        Some(Ok(None)) => check_worktree_with_trust(dir, &trust),
        None => checked_worktree_with_trust(dir, &trust),
    }
}

/// A matching thread-local binding, with its failure or ended state preserved.
fn bound_checkout(dir: &Path, trust: &WorktreeTrust) -> Option<io::Result<Option<Checkout>>> {
    BOUND.with(|b| {
        let bound = b.borrow();
        if bound.is_empty() {
            return None;
        }
        let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        // Named as it was checked but no longer there (the folder became a
        // link elsewhere): refused, not read from wherever it leads now.
        bound
            .iter()
            .rev()
            .find(|(t, top, _)| t == trust && (*top == real || top == dir))
            .map(|(_, top, c)| match c {
                Some(c) if *top == real => Ok(Some(c.clone())),
                Some(_) => Err(failure(format!(
                    "{}: it now resolves to {}, not the worktree checked for this read",
                    dir.display(),
                    real.display()
                ))),
                None => Ok(None),
            })
    })
}

/// The trusted worktree `dir` is in, for a read (decided 2026-10-31: cache
/// repeated checks within one process, for read paths only). Anything
/// immediately before a write calls [`check_worktree`] or
/// [`ready_to_write`] instead, which always check again.
///
/// - What's cached: the [`Checkout`] a check returned (its folders and
///   object format), for this canonical folder and trust context. The
///   hooks its config defines aren't part of it: each command reads them
///   through [`config_hooks`]'s cache, kept only while the config files
///   are unchanged.
/// - For how long: this process, until [`fresh_reads`] clears it. A
///   long-running process (a supervisor's turns, a server's requests)
///   must call it at the start of each turn or request.
/// - What else invalidates it: every fresh check of the folder replaces
///   its entry, and a fresh check that fails removes it, with every entry
///   for a folder inside that worktree.
pub fn checked_worktree(dir: &Path) -> io::Result<Checkout> {
    checked_worktree_with_trust(dir, &WorktreeTrust::current())
}

/// [`checked_worktree`] with exactly these pins.
pub fn checked_worktree_with_trust(dir: &Path, trust: &WorktreeTrust) -> io::Result<Checkout> {
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let known = CHECKOUTS.lock().ok().and_then(|list| {
        list.iter()
            .find(|(d, t, _)| *d == real && t == trust)
            .map(|(_, _, c)| c.clone())
    });
    match known {
        Some(checkout) => Ok(checkout),
        None => check_worktree_with_trust(dir, trust),
    }
}

/// Forgets every check [`checked_worktree`] would reuse, so the next read
/// of each folder checks it again.
pub fn fresh_reads() {
    FRESH_READS.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut list) = CHECKOUTS.lock() {
        list.clear();
    }
    if let Ok(mut list) = VALUES.lock() {
        list.clear();
    }
    if let Ok(mut list) = PARSED.lock() {
        list.clear();
    }
    tracking::forget();
    hooks::forget_answers();
    objects::forget();
}

/// A file's identity and last change, `None` when it's missing: a value
/// read from git is kept only while every file it was read from has the
/// same stamp.
type FileStamp = Option<(u64, u64, u64, i64, i64, i64, i64)>;

/// The stamp of `path`, or `None` when it can't be stamped (unreadable, or
/// a link, whose target the stamp wouldn't see): then nothing is kept.
fn file_stamp(path: &Path) -> Option<FileStamp> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => None,
        Ok(m) => Some(Some((
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        ))),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

/// Files that can change a committed graph authority: repository config,
/// refs, and worktree registrations/HEADs. Comparing snapshots does no Git
/// I/O. This is an invalidation hint only; changes still require a fresh,
/// trusted authority read before they can affect a running supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryState(Vec<(PathBuf, FileStamp)>);

pub fn repository_state(checkout: &Checkout) -> io::Result<RepositoryState> {
    fn add(paths: &mut Vec<PathBuf>, path: PathBuf, depth: usize) -> io::Result<()> {
        if paths.len() >= 100_000 || depth > 64 {
            return Err(failure("repository watch exceeds its file limit"));
        }
        paths.push(path.clone());
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {
                for entry in fs::read_dir(path)? {
                    let entry = entry?;
                    if !entry.file_name().as_encoded_bytes().ends_with(b".lock") {
                        add(paths, entry.path(), depth + 1)?;
                    }
                }
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        Ok(())
    }
    let mut paths = vec![checkout.top.join(".git")];
    for dir in [&checkout.common, &checkout.git_dir] {
        for name in [
            "HEAD",
            "config",
            "config.worktree",
            "commondir",
            "gitdir",
            "packed-refs",
        ] {
            paths.push(dir.join(name));
        }
        add(&mut paths, dir.join("refs"), 0)?;
    }
    let worktrees = checkout.common.join("worktrees");
    paths.push(worktrees.clone());
    match fs::read_dir(&worktrees) {
        Ok(entries) => {
            for entry in entries {
                let dir = entry?.path();
                // Do not watch logs or private indexes: only registration and
                // ref files select committed authority.
                for name in [
                    "HEAD",
                    "gitdir",
                    "commondir",
                    "config.worktree",
                    "packed-refs",
                ] {
                    paths.push(dir.join(name));
                }
                add(&mut paths, dir.join("refs"), 0)?;
                if let Ok(back) = read_small(&dir.join("gitdir")) {
                    paths.push(PathBuf::from(back.trim()));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    paths.sort();
    paths.dedup();
    stamps_of(paths)
        .map(RepositoryState)
        .ok_or_else(|| failure("repository watch cannot stamp its inputs"))
}

/// What a kept value was read for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ValueKey {
    /// A key of a repository's own config file ([`common_config`]).
    Config { common: PathBuf, key: String },
    /// What `purpose` reads of a ref ([`has_ref`], [`cached_ref`]), seen
    /// from a worktree's git folder.
    Ref {
        git_dir: PathBuf,
        name: String,
        purpose: &'static str,
    },
}

/// One value read from git, with the stamps of every file it was read
/// from, taken before the read.
struct KeptValue {
    key: ValueKey,
    common: PathBuf,
    stamps: Vec<(PathBuf, FileStamp)>,
    value: Option<String>,
}

/// Values read from git (decided 2026-11-04, e-gitcache: f-tests step 5's
/// remainder). Like [`checked_worktree`]'s cache, for this process until
/// [`fresh_reads`]; and a value is used again only while every file it was
/// read from is unchanged, so a ref, HEAD or config written by anyone
/// (mdkg's writer or another git) is read again. [`ready_to_write`] drops
/// the repository's values outright.
static VALUES: Mutex<Vec<KeptValue>> = Mutex::new(Vec::new());

/// The stamps of `paths`, or `None` if one can't be stamped.
fn stamps_of(paths: Vec<PathBuf>) -> Option<Vec<(PathBuf, FileStamp)>> {
    paths
        .into_iter()
        .map(|p| file_stamp(&p).map(|s| (p, s)))
        .collect()
}

/// The value kept for `key`, if every file it was read from is unchanged.
fn kept_value(key: &ValueKey) -> Option<Option<String>> {
    let list = VALUES.lock().ok()?;
    let kept = list.iter().find(|k| k.key == *key)?;
    kept.stamps
        .iter()
        .all(|(path, stamp)| file_stamp(path).as_ref() == Some(stamp))
        .then(|| kept.value.clone())
}

fn keep_value(
    key: ValueKey,
    common: &Path,
    stamps: Vec<(PathBuf, FileStamp)>,
    value: Option<String>,
) {
    if let Ok(mut list) = VALUES.lock() {
        list.retain(|k| k.key != key);
        list.push(KeptValue {
            key,
            common: common.to_path_buf(),
            stamps,
            value,
        });
    }
}

/// Forgets every value kept for the repository whose common dir is
/// `common`.
fn forget_values(common: &Path) {
    if let Ok(mut list) = VALUES.lock() {
        list.retain(|k| k.common != common);
    }
}

/// Reads `key` through the value cache: the kept value while the files
/// `paths` names stamp the same, else `read`, kept when `paths` is `Some`,
/// every file stamps, and `read` says its answer is git's own (a git that
/// failed to run, timed out or erred answers nothing to keep). Stamped
/// before reading, so a change during the read is seen next time.
fn cached_value(
    key: ValueKey,
    common: &Path,
    paths: Option<Vec<PathBuf>>,
    read: impl FnOnce() -> (Option<String>, bool),
) -> Option<String> {
    if paths.is_some()
        && let Some(value) = kept_value(&key)
    {
        return value;
    }
    let stamps = paths.and_then(stamps_of);
    let (value, answered) = read();
    if answered && let Some(stamps) = stamps {
        keep_value(key, common, stamps, value.clone());
    }
    value
}

/// How many times [`fresh_reads`] has run in this process.
static FRESH_READS: AtomicU64 = AtomicU64::new(0);

/// How many times this process called [`fresh_reads`], for tests that
/// check a loop resets each turn or request.
pub fn fresh_reads_count() -> u64 {
    FRESH_READS.load(Ordering::Relaxed)
}

/// The git program, found on `$PATH` without its empty or relative entries
/// (which would find a `git` in whatever folder this runs in), and that
/// `$PATH` cleaned the same way for git's own children. The launcher's git
/// uses it too (audit, 2026-10-22).
pub fn git_program() -> &'static (PathBuf, std::ffi::OsString) {
    static GIT: OnceLock<(PathBuf, std::ffi::OsString)> = OnceLock::new();
    GIT.get_or_init(|| find_git(std::env::var_os("PATH").as_deref()))
}

/// [`git_program`] for the search path `path`.
pub fn find_git(path: Option<&std::ffi::OsStr>) -> (PathBuf, std::ffi::OsString) {
    let dirs: Vec<PathBuf> = path
        .map(|p| {
            std::env::split_paths(p)
                .filter(|d| d.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    let program = dirs
        .iter()
        .map(|d| d.join("git"))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
        // Not found: spawning fails with "not found" as before.
        .unwrap_or_else(|| PathBuf::from("/usr/bin/git"));
    let path = std::env::join_paths(&dirs).unwrap_or_default();
    (program, path)
}

/// A git command in `dir` that no checkout can steer through hooks,
/// fsmonitor, replace objects, grafts, a shallow file, the commit-graph,
/// attributes, lazy fetches, a transport, or an inherited `GIT_*` location
/// (orchestrator, 2026-10-21, from the launcher's hardening). Not yet tied
/// to a worktree: only for finding and checking one.
fn hardened(dir: &Path) -> Command {
    let (program, path) = git_program();
    let mut c = Command::new(program);
    c.env("PATH", path);
    for var in CLEARED {
        c.env_remove(var);
    }
    // `/dev/null/none` can't be opened, which git reads as "none", with no
    // deprecation chatter (as `/dev/null` would print for grafts).
    c.env("GIT_GRAFT_FILE", "/dev/null/none")
        .env("GIT_SHALLOW_FILE", "/dev/null/none")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .arg("--no-replace-objects")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.commitGraph=false",
            "-c",
            "core.attributesFile=/dev/null",
        ])
        .arg("-C")
        .arg(dir)
        .stdin(Stdio::null())
        .process_group(0);
    c
}

/// A git command for the worktree `dir` is in, run in `dir`. Its only way
/// to run is [`Git::run`]: bounded in time, outputs drained, stdin closed
/// unless fed. The worktree is checked first, through the read cache
/// ([`checked_worktree`]), and then named outright; a worktree that fails
/// the check runs nothing. A write (staging, committing, merging, updating
/// a ref) calls [`ready_to_write`] or [`check_worktree`] first, which check
/// again and leave the fresh result for this command to use.
///
/// Attributes come from the empty tree (`--attr-source`, git 2.41 or
/// later, which older git refuses rather than ignores), so no filter or
/// merge driver a checkout names ever runs; our commits ignore eol/text
/// attributes (orchestrator, 2026-10-21). The repository's own
/// `info/attributes` and config are trusted like the rest of its git
/// folder.
#[derive(Debug)]
pub struct Git {
    command: Command,
    refused: Option<io::Error>,
}

/// The events git runs hooks for: each is switched off by name, for git
/// that switches hooks off per event.
pub const HOOK_EVENTS: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

/// A hardened git command in `dir`.
pub fn command(dir: &Path) -> Git {
    let mut command = hardened(dir);
    match checkout_for(dir) {
        Ok(checkout) => {
            command
                .env("GIT_COMMON_DIR", &checkout.common)
                .arg(format!("--attr-source={}", checkout.empty_tree));
            // Hooks config defines (git 2.54 and later runs
            // `hook.<name>.command` whatever `core.hooksPath` says) are
            // each switched off; a worktree whose hooks can't be read runs
            // nothing.
            match config_hooks(&checkout.git_dir, &checkout.common) {
                Ok(hooks) => switch_off_hooks(&mut command, &hooks),
                Err(e) => {
                    return Git {
                        command,
                        refused: Some(failure(format!("{}: {e}", checkout.top.display()))),
                    };
                }
            }
            command
                .arg("--git-dir")
                .arg(&checkout.git_dir)
                .arg("--work-tree")
                .arg(&checkout.top);
            Git {
                command,
                refused: None,
            }
        }
        Err(e) => Git {
            command,
            refused: Some(e),
        },
    }
}

/// [`command`] for `git config` and `git var` reads, which run no hook:
/// the same checked worktree and hardening, without reading which hooks
/// config defines (a `git config` run of its own, whenever the config
/// files change) to switch them off. Never for a command that can run a
/// hook.
pub fn config_command(dir: &Path) -> Git {
    let mut command = hardened(dir);
    match checkout_for(dir) {
        Ok(checkout) => {
            command
                .env("GIT_COMMON_DIR", &checkout.common)
                .arg(format!("--attr-source={}", checkout.empty_tree))
                .arg("--git-dir")
                .arg(&checkout.git_dir)
                .arg("--work-tree")
                .arg(&checkout.top);
            Git {
                command,
                refused: None,
            }
        }
        Err(e) => Git {
            command,
            refused: Some(e),
        },
    }
}

/// A git command against a common directory itself (`common_dir`'s
/// answer), with no work tree: for object reads such as resolving a SHA or
/// checking ancestry, which every worktree shares and no checkout's own
/// state may change (the ledger's SHA checks, edd-01a1878e A27 rule 5).
/// Hardened as [`command`] is, with `--git-dir` named outright and the
/// hooks the common config defines switched off, with every event's; a
/// common directory whose hooks can't be read runs nothing.
pub fn common_command(common: &Path) -> Git {
    let mut command = hardened(common);
    match config_hooks(common, common) {
        Ok(hooks) => {
            switch_off_hooks(&mut command, &hooks);
            command.arg("--git-dir").arg(common);
            Git {
                command,
                refused: None,
            }
        }
        Err(e) => Git {
            command,
            refused: Some(e),
        },
    }
}

/// Switches off the hooks config defines (`names`, from [`hook_names`]) and
/// every event's, for `cmd`. Through the environment, so no name (even one
/// holding `=`) escapes its key; every event too (git 2.55's switch).
pub fn switch_off_hooks(cmd: &mut Command, names: &[std::ffi::OsString]) {
    let names = names
        .iter()
        .map(std::ffi::OsString::as_os_str)
        .chain(HOOK_EVENTS.iter().map(std::ffi::OsStr::new));
    let mut count = 0;
    for name in names {
        let mut key = std::ffi::OsString::from("hook.");
        key.push(name);
        key.push(".enabled");
        cmd.env(format!("GIT_CONFIG_KEY_{count}"), key)
            .env(format!("GIT_CONFIG_VALUE_{count}"), "false");
        count += 1;
    }
    cmd.env("GIT_CONFIG_COUNT", count.to_string());
}

/// A hardened git command in the bare repository `git_dir`, with no
/// worktree check: for a repository mdkg writes and checks itself, such as
/// the push runner's private one (S38, orchestrator on #10729). It has
/// [`command`]'s hardening (no inherited `GIT_*` location, hooks off, no
/// lazy fetch, no replace objects, grafts or shallow file, and no
/// transport), with `--git-dir` named outright, and no system or global
/// config (`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`), so only
/// the repository's own config, which its writer checks, applies (Terra 2
/// #10767). A relative `git_dir` runs nothing.
pub fn bare_command(git_dir: &Path) -> Git {
    let mut command = hardened(git_dir);
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    switch_off_hooks(&mut command, &[]);
    command.arg("--git-dir").arg(git_dir);
    let refused = (!git_dir.is_absolute()).then(|| {
        failure(format!(
            "{} isn't an absolute git folder",
            git_dir.display()
        ))
    });
    Git { command, refused }
}

/// What [`Git::ssh_push`] sets through git's config environment, beside
/// the hooks [`switch_off_hooks`] switches off: S38's push settings.
const SSH_PUSH_CONFIG: [(&str, &str); 3] = [
    ("protocol.allow", "never"),
    ("protocol.ssh.allow", "always"),
    ("push.recurseSubmodules", "no"),
];

/// The inherited `GIT_*` and `SSH_*` variables `cmd` doesn't set itself:
/// each is removed for an ssh push.
fn inherited_git_and_ssh(
    cmd: &Command,
    inherited: impl Iterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let set: Vec<&std::ffi::OsStr> = cmd.get_envs().map(|(k, _)| k).collect();
    inherited
        .filter(|k| {
            let b = k.as_encoded_bytes();
            (b.starts_with(b"GIT_") || b.starts_with(b"SSH_")) && !set.contains(&k.as_os_str())
        })
        .collect()
}

/// Appends one entry to git's config environment (`GIT_CONFIG_COUNT`,
/// `GIT_CONFIG_KEY_<n>`, `GIT_CONFIG_VALUE_<n>`), after those set already.
fn add_config(cmd: &mut Command, key: &str, value: &str) {
    let count: usize = cmd
        .get_envs()
        .find(|(k, _)| *k == "GIT_CONFIG_COUNT")
        .and_then(|(_, v)| v?.to_str()?.parse().ok())
        .unwrap_or(0);
    cmd.env(format!("GIT_CONFIG_KEY_{count}"), key)
        .env(format!("GIT_CONFIG_VALUE_{count}"), value)
        .env("GIT_CONFIG_COUNT", (count + 1).to_string());
}

impl Git {
    /// Lets this one command push over ssh, and over nothing else, with
    /// S38's settings: `GIT_ALLOW_PROTOCOL=ssh` in place of `none`;
    /// `protocol.allow=never`, `protocol.ssh.allow=always` and
    /// `push.recurseSubmodules=no`; no system or global config
    /// (`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`); every
    /// inherited `GIT_*` and `SSH_*` variable removed; and
    /// `GIT_SSH_COMMAND` set to `ssh_command`, which the caller builds
    /// (it names the identity and known hosts). Opt-in: no other command
    /// gets a transport. With `SSH_AUTH_SOCK` gone too, ssh reaches no
    /// agent: the identity must be a key file usable without one, and
    /// without a passphrase under `BatchMode`.
    pub fn ssh_push(mut self, ssh_command: &str) -> Self {
        let inherited = std::env::vars_os().map(|(k, _)| k);
        for k in inherited_git_and_ssh(&self.command, inherited) {
            self.command.env_remove(k);
        }
        for (key, value) in SSH_PUSH_CONFIG {
            add_config(&mut self.command, key, value);
        }
        self.command
            .env("GIT_ALLOW_PROTOCOL", "ssh")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_SSH_VARIANT", "ssh")
            .env("GIT_SSH_COMMAND", ssh_command);
        self
    }
}

/// What [`Git::source_fetch`] sets through git's config environment
/// beside each transport's own `protocol.<name>.allow`: no other
/// transport, objects checked on transfer, every fetched pack kept whole
/// (never unpacked into loose objects), no submodule fetched, and no
/// maintenance started.
const SOURCE_FETCH_CONFIG: [(&str, &str); 7] = [
    ("protocol.allow", "never"),
    ("transfer.fsckObjects", "true"),
    ("fetch.unpackLimit", "1"),
    ("fetch.recurseSubmodules", "no"),
    ("submodule.recurse", "false"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
];

impl Git {
    /// Lets this one command fetch a source (format document §8, run only
    /// on an explicit `source fetch`, `outdated` or `update`) over the
    /// `allowed` ones of https, ssh and a local file path, and nothing
    /// else, on top of [`bare_command`]'s hardening: no hook runs, no
    /// system or global config, nothing can prompt. Beside
    /// [`SOURCE_FETCH_CONFIG`]: `protocol.<name>.allow=always` and
    /// `GIT_ALLOW_PROTOCOL` for the allowed ones alone (`none` when none
    /// is); and ssh in BatchMode on every
    /// call ([`source_ssh_command`]): the user's own `GIT_SSH_COMMAND` or
    /// `GIT_SSH` (and an ssh agent) is kept, so the user's keys work as
    /// graph sync's do, with BatchMode added to it. Opt-in: no other
    /// command gets a transport.
    pub fn source_fetch(mut self, allowed: source::Transports) -> Self {
        for (key, value) in SOURCE_FETCH_CONFIG {
            add_config(&mut self.command, key, value);
        }
        let names = allowed.names();
        for name in &names {
            add_config(
                &mut self.command,
                &format!("protocol.{name}.allow"),
                "always",
            );
        }
        let allow = if names.is_empty() {
            "none".to_string()
        } else {
            names.join(":")
        };
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        if let Some(ssh) = source_ssh_command(
            var("GIT_SSH_COMMAND").as_deref(),
            var("GIT_SSH").as_deref(),
            var("GIT_SSH_VARIANT").as_deref(),
        ) {
            self.command.env("GIT_SSH_COMMAND", ssh);
        }
        self.command
            .env("GIT_ALLOW_PROTOCOL", allow)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "Never")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GIT_ASKPASS", "false");
        self
    }
}

/// The ssh options every source fetch's ssh call gets: no prompt, and a
/// bounded connect.
const SOURCE_SSH_OPTIONS: &str = "-o BatchMode=yes -o ConnectTimeout=15";

/// The `GIT_SSH_COMMAND` a source fetch runs, from the user's
/// `GIT_SSH_COMMAND`, `GIT_SSH` and `GIT_SSH_VARIANT` (each when set and
/// not empty): BatchMode on every call. The user's command with
/// [`SOURCE_SSH_OPTIONS`] after its own words (ssh takes the first value
/// of an option, so one the user set stays theirs); else `GIT_SSH`'s
/// program, quoted, with them; else `ssh` with them. A PuTTY variant
/// (`plink`, `putty`, `tortoiseplink`, by `GIT_SSH_VARIANT` or the
/// program's name) gets `-batch`, its BatchMode. `None` leaves the user's
/// setting as it is: the `simple` variant, which takes no option, and a
/// `GIT_SSH` path that isn't UTF-8.
pub fn source_ssh_command(
    ssh_command: Option<&std::ffi::OsStr>,
    ssh: Option<&std::ffi::OsStr>,
    variant: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let base = match (ssh_command, ssh) {
        (Some(cmd), _) => cmd.to_str()?.to_string(),
        (None, Some(program)) => {
            let program = program.to_str()?;
            mdkg_format::shell::quote_posix(program)
        }
        (None, None) => return Some(format!("ssh {SOURCE_SSH_OPTIONS}")),
    };
    let named = |name: &str| -> String {
        let first = name.trim_start().trim_start_matches('\'');
        let first = first.split([' ', '\'']).next().unwrap_or_default();
        let file = first.rsplit('/').next().unwrap_or_default();
        file.strip_suffix(".exe")
            .unwrap_or(file)
            .to_ascii_lowercase()
    };
    let kind = match variant.and_then(|v| v.to_str()) {
        Some(v) if v != "auto" => v.to_ascii_lowercase(),
        _ => named(&base),
    };
    match kind.as_str() {
        "simple" => None,
        "plink" | "putty" | "tortoiseplink" => Some(format!("{base} -batch")),
        _ => Some(format!("{base} {SOURCE_SSH_OPTIONS}")),
    }
}

/// The inherited `GIT_*` variables a [`user_config_command`] or
/// [`network_command`] keeps: the user's own ssh setup.
const USER_SSH: &[&str] = &["GIT_SSH", "GIT_SSH_COMMAND", "GIT_SSH_VARIANT"];

/// Git as the user's own `git push` from the checkout `top` (its own git
/// folder `git_dir`, of the clone whose common folder is `common`) sees its
/// configuration: [`common_command`]'s hardening (bounded, outputs
/// drained, stdin closed, a process group of its own, no fsmonitor,
/// replace objects or grafts), with the user's setup given back:
///
/// - no hook switched off (`GIT_CONFIG_COUNT=0`; the hooks path stays
///   `/dev/null` until [`network_command`] names the user's);
/// - `GIT_ALLOW_PROTOCOL` removed, so the user's `protocol.*` config
///   decides;
/// - every inherited `GIT_*` variable cleared but `GIT_SSH`,
///   `GIT_SSH_COMMAND` and `GIT_SSH_VARIANT` (so `GIT_CONFIG_GLOBAL` and
///   friends don't apply);
/// - nothing can prompt: `GIT_TERMINAL_PROMPT=0`, `GCM_INTERACTIVE=Never`,
///   `SSH_ASKPASS_REQUIRE=never`, `GIT_ASKPASS=false`.
///
/// Every read of remote configuration that graph sync's approval and
/// guard make goes through this one view, as the network command does, so
/// what's approved is what's contacted. The caller verifies `top` and
/// `git_dir` belong to `common` (graph sync's `checkout`).
pub fn user_config_command(common: &Path, git_dir: &Path, top: &Path) -> Git {
    let mut git = common_command(common)
        // Cancels `switch_off_hooks`'s entries: no hook is switched off.
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_ALLOW_PROTOCOL")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GIT_ASKPASS", "false");
    for (key, _) in std::env::vars_os() {
        let b = key.as_encoded_bytes();
        if b.starts_with(b"GIT_")
            && !USER_SSH.iter().any(|k| key == *k)
            && !["GIT_TERMINAL_PROMPT", "GIT_ASKPASS", "GIT_CONFIG_COUNT"]
                .iter()
                .any(|k| key == *k)
        {
            git = git.env_remove(&key);
        }
    }
    // A later `-C` (absolute), `--git-dir` and `--work-tree` set where it
    // runs.
    git.arg("-C")
        .arg(top)
        .arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(top)
}

/// A git command that talks to a remote for graph sync (edd-01a18867, G9):
/// [`user_config_command`], plus
///
/// - **hooks run**: the user's `core.hooksPath` (a relative one made
///   absolute against `top`, as a plain `git push` from there finds it;
///   `~/` and `%(prefix)/` left for git to expand), or the clone's `hooks`
///   folder, in place of `/dev/null`, so `pre-push` runs;
/// - with no ssh setup of the user's (`GIT_SSH`, `GIT_SSH_COMMAND` or
///   `core.sshCommand`), `ssh -o BatchMode=yes -o ConnectTimeout=15`;
/// - `transfer.fsckObjects=true`.
///
/// The user's value of a key is the last one git reads outside the
/// hardened runner's own `-c` (scope `command`), in the same view.
/// `common` must be canonical, as the caller's checkout check leaves it.
pub fn network_command(common: &Path, git_dir: &Path, top: &Path) -> io::Result<Git> {
    let hooks = network_hooks_path(common, git_dir, top)?;
    let mut git = user_config_command(common, git_dir, top);
    let user_ssh = USER_SSH[..2]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
        || user_value(common, git_dir, top, "core.sshCommand")?.is_some();
    if !user_ssh {
        git = git.env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o ConnectTimeout=15",
        );
    }
    // A later `-c` wins over the hardened runner's.
    Ok(git.args([
        "-c",
        &format!("core.hooksPath={hooks}"),
        "-c",
        "transfer.fsckObjects=true",
    ]))
}

/// The user's value of `key`, as [`network_command`] reads it: the last
/// one git reads in [`user_config_command`]'s view outside the hardened
/// runner's own `-c` (scope `command`), trimmed; `None` when unset or empty.
fn user_value(common: &Path, git_dir: &Path, top: &Path, key: &str) -> io::Result<Option<String>> {
    let out = user_config_command(common, git_dir, top)
        .args(["config", "--show-scope", "--get-all", key])
        .run(None)?;
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(scope, _)| *scope != "command")
        .map(|(_, v)| v.trim().to_owned())
        .next_back()
        .filter(|v| !v.is_empty()))
}

/// The hooks folder [`network_command`] runs hooks from, as it passes it
/// to git: the user's `core.hooksPath` (a relative one made absolute
/// against `top`; `~/` and `%(prefix)/` left for git to expand), or the
/// clone's `hooks` folder.
pub fn network_hooks_path(common: &Path, git_dir: &Path, top: &Path) -> io::Result<String> {
    Ok(match user_value(common, git_dir, top, "core.hooksPath")? {
        Some(p) if Path::new(&p).is_absolute() || p.starts_with('~') || p.starts_with("%(") => p,
        Some(p) => top.join(p).to_string_lossy().into_owned(),
        None => common.join("hooks").to_string_lossy().into_owned(),
    })
}

/// Signals git's whole process group (git and anything it started).
fn signal_group(pid: u32, signal: &str) {
    for kill in ["/bin/kill", "/usr/bin/kill"] {
        if Path::new(kill).exists() {
            Command::new(kill)
                .args([signal, "--", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok();
            return;
        }
    }
}

impl Git {
    /// Reads only the repository's own config: no global or system file
    /// (`GIT_CONFIG_*` overrides are always cleared).
    pub fn own_config_only(mut self) -> Self {
        self.command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_SYSTEM");
        self
    }

    pub fn arg(mut self, arg: impl AsRef<std::ffi::OsStr>) -> Self {
        self.command.arg(arg);
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.command.args(args);
        self
    }

    /// Sets one environment variable for this command only (a later
    /// `env` of the same key wins).
    pub fn env(
        mut self,
        key: impl AsRef<std::ffi::OsStr>,
        value: impl AsRef<std::ffi::OsStr>,
    ) -> Self {
        self.command.env(key, value);
        self
    }

    /// Removes one inherited environment variable for this command only.
    pub fn env_remove(mut self, key: impl AsRef<std::ffi::OsStr>) -> Self {
        self.command.env_remove(key);
        self
    }

    /// Runs to the end within the time limit, feeding `input` to stdin
    /// when given and collecting both outputs on threads. At the limit, the
    /// whole group gets SIGTERM (so git removes its lock files), then
    /// SIGKILL.
    pub fn run(self, input: Option<&[u8]>) -> io::Result<std::process::Output> {
        if let Some(refused) = self.refused {
            return Err(refused);
        }
        run(self.command, input)
    }
}

thread_local! {
    /// Git commands this thread started through [`run`].
    static RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The git blob id of `bytes` as `git hash-object --no-filters` gives
/// it, computed in process: in SHA-1 when `like` (an id of the same
/// repository) is 40 hex digits, in SHA-256 when it's 64. `None` for any
/// other length.
pub fn blob_id(bytes: &[u8], like: &str) -> Option<String> {
    let kind = match like.len() {
        40 => gix::hash::Kind::Sha1,
        64 => gix::hash::Kind::Sha256,
        _ => return None,
    };
    gix::objs::compute_hash(kind, gix::objs::Kind::Blob, bytes)
        .ok()
        .map(|id| id.to_string())
}

/// How many git commands this thread has started, for tests that check a
/// read is served from [`checked_worktree`]'s cache or the value cache.
#[doc(hidden)]
pub fn git_runs() -> u64 {
    RUNS.with(std::cell::Cell::get)
}

/// Runs `cmd` as [`Git::run`] describes.
fn run(mut cmd: Command, input: Option<&[u8]>) -> io::Result<std::process::Output> {
    RUNS.with(|n| n.set(n.get() + 1));
    #[cfg(test)]
    if let Some(output) = children::git_fixture_output(&cmd, input) {
        return output;
    }
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let tracked = children::spawn(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()))?;
    let pid = tracked.id();
    let (stdin, stdout, stderr) = {
        let mut child = tracked.child();
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    };
    let writer = match (input, stdin) {
        (Some(bytes), Some(mut stdin)) => {
            let bytes = bytes.to_vec();
            Some(std::thread::spawn(move || stdin.write_all(&bytes)))
        }
        _ => None,
    };
    let collect = |pipe: Option<Box<dyn Read + Send>>| {
        let (send, recv) = mpsc::channel();
        std::thread::spawn(move || {
            send.send(children::read_output(pipe)).ok();
        });
        recv
    };
    let stdout = collect(stdout.map(|p| Box::new(p) as Box<dyn Read + Send>));
    let stderr = collect(stderr.map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + time_limit();
    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("git didn't finish within {} ms", time_limit().as_millis()),
        )
    };
    let stop = |child: &mut std::process::Child| {
        signal_group(pid, "-TERM");
        let grace = Instant::now() + Duration::from_secs(2);
        while Instant::now() < grace {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        signal_group(pid, "-KILL");
        child.kill().ok();
        child.wait().ok();
    };
    let status = loop {
        let waited = tracked.child().try_wait()?;
        match waited {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                stop(&mut tracked.child());
                return Err(timed_out());
            }
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    };
    // Something git started may still hold its outputs open: reading
    // them is bounded by the same limit, with a moment's grace for a git
    // that finished right at it.
    let remaining = || {
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(1))
    };
    let (Ok(stdout), Ok(stderr)) = (
        stdout.recv_timeout(remaining()),
        stderr.recv_timeout(remaining()),
    ) else {
        signal_group(pid, "-KILL");
        return Err(timed_out());
    };
    // A writer cut short by git exiting early is told by git's own
    // status and output, not by the broken pipe.
    if let Some(w) = writer
        && let Ok(Err(e)) = w.join()
        && e.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(e);
    }
    Ok(std::process::Output {
        status,
        stdout: stdout?,
        stderr: stderr?,
    })
}

/// `O_NONBLOCK`, so opening a FIFO planted where a file belongs can't hang.
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "mips", target_arch = "mips64")
))]
const O_NONBLOCK: i32 = 0o200;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "sparc", target_arch = "sparc64")
))]
const O_NONBLOCK: i32 = 0x4000;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "sparc",
        target_arch = "sparc64"
    ))
))]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const O_NONBLOCK: i32 = 0x0004;

/// A small regular file's text (the first 4 KiB), read without blocking on
/// a FIFO planted in its place.
pub fn read_small(path: &Path) -> io::Result<String> {
    // Strict: a path that isn't UTF-8 is an error, never a look-alike.
    String::from_utf8(read_capped(path, 4096)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// A small file's text, decoded lossily, for ref names only: bytes that
/// aren't UTF-8 (git allows them in ref names) read as U+FFFD, which the
/// ASCII rule refuses.
fn read_ref_names(path: &Path, cap: u64) -> io::Result<String> {
    // One byte past the cap tells a file of exactly `cap` bytes from one
    // cut short, which is never read as the whole list.
    let bytes = read_capped(path, cap + 1)?;
    if bytes.len() as u64 > cap {
        return Err(failure(format!(
            "{} is too long to read whole",
            path.display()
        )));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Up to `cap` bytes of a regular file, without blocking on a FIFO.
pub fn read_capped(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(failure(format!("{} isn't a regular file", path.display())));
    }
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// What git makes of `dir`: its git folder, common dir and top folder
/// (canonical), and the object format. Also refuses git older than 2.41,
/// which has no `--attr-source`.
fn locate(dir: &Path) -> io::Result<(PathBuf, PathBuf, PathBuf, String)> {
    // The common layouts in-process, `core.worktree` too; git answers the
    // rest.
    if let Some(found) = discover::locate(dir) {
        return found.map_err(|why| failure(format!("{}: {why}", dir.display())));
    }
    let mut c = hardened(dir);
    // Read lazily, so the SHA-1 tree passes in a SHA-256 repository here.
    c.arg(format!("--attr-source={EMPTY_TREE_SHA1}")).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
        "--git-common-dir",
        "--show-toplevel",
        "--show-object-format",
    ]);
    let out = run(c, None)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        if stderr.contains("--attr-source") {
            return Err(failure(format!(
                "mdkg needs Git {} or later (this Git has no --attr-source)",
                minimum_version()
            )));
        }
        return Err(failure(format!("git rev-parse: {}", stderr.trim())));
    }
    let text = String::from_utf8(out.stdout).map_err(|e| failure(e.to_string()))?;
    let fields: Vec<&str> = text
        .strip_suffix('\n')
        .unwrap_or(&text)
        .split('\n')
        .collect();
    let [git_dir, common, top, format] = fields[..] else {
        return Err(failure(format!(
            "{}: git's view of this folder can't be read (a newline in a path?)",
            dir.display()
        )));
    };
    Ok((
        fs::canonicalize(git_dir)?,
        fs::canonicalize(common)?,
        fs::canonicalize(top)?,
        format.to_string(),
    ))
}

/// Checks that `dir` is in a real worktree of its repository, so git can't
/// be steered elsewhere, and remembers it for every later [`command`]:
/// - seen from its top folder, the worktree is the same one (no
///   `core.worktree` lending another checkout);
/// - its git folder is the common dir, reached through a `.git` folder (or,
///   for a submodule or a separate git dir, a `.git` file), or
///   `<common>/worktrees/<name>`, reached through a plain `.git` file that
///   its own `gitdir` file names back.
///
/// With `$MDKG_TRUSTED_COMMON_DIR` set (an absolute path, for the launcher
/// and the MCP server to set from their own root), the common dir must be
/// that one, a `.git` link is refused, and a `.git` file reaching the
/// common dir needs the common dir's `core.worktree` to name this top.
pub fn check_worktree(dir: &Path) -> io::Result<Checkout> {
    check_worktree_with_trust(dir, &WorktreeTrust::current())
}

/// Check using exactly these pins, without reading daemon environment.
/// Always checks again: a failure also drops what [`checked_worktree`]
/// kept for the folder and for any folder inside its worktree.
pub fn check_worktree_with_trust(dir: &Path, trust: &WorktreeTrust) -> io::Result<Checkout> {
    let checked = check_fresh(dir, trust);
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if checked.is_err()
        && let Ok(mut list) = CHECKOUTS.lock()
    {
        list.retain(|(d, _, c)| *d != real && !real.starts_with(&c.top));
    }
    // This thread's bindings follow the fresh answer too.
    BOUND.with(|b| {
        for (t, top, bound) in b.borrow_mut().iter_mut() {
            if t != trust {
                continue;
            }
            match &checked {
                Ok(fresh) if *top == fresh.top => *bound = Some(fresh.clone()),
                // The folder, or one inside it, now belongs to a worktree
                // that contains the bound top: the binding no longer holds.
                Ok(fresh) if real.starts_with(&*top) && top.starts_with(&fresh.top) => {
                    *bound = None
                }
                Err(_) if real.starts_with(&*top) => *bound = None,
                _ => {}
            }
        }
    });
    checked
}

fn check_fresh(dir: &Path, trust: &WorktreeTrust) -> io::Result<Checkout> {
    let (real, checkout) = discover::check_checkout(dir, trust, locate, worktree_setting)?;
    // Under the folder and the top, replacing what an earlier check left.
    if let Ok(mut list) = CHECKOUTS.lock() {
        list.retain(|(d, _, _)| *d != real && *d != checkout.top);
        list.push((real, trust.clone(), checkout.clone()));
        list.push((checkout.top.clone(), trust.clone(), checkout.clone()));
    }
    Ok(checkout)
}

/// Validate the layout and launcher pins for a located checkout. The caller
/// supplies its config reader so strict reads never take a Git fallback.
fn validate_checkout(
    dir: &Path,
    trust: &WorktreeTrust,
    (git_dir, common, top, format): (PathBuf, PathBuf, PathBuf, String),
    common_worktree: impl FnOnce(&Path) -> Option<PathBuf>,
) -> io::Result<Checkout> {
    let refuse = |why: String| failure(format!("{}: {why}", dir.display()));
    let common_pinned = match &trust.common {
        None => false,
        Some(pin) => {
            let pin = pin.clone();
            if !pin.is_absolute() {
                return Err(refuse(
                    "$MDKG_TRUSTED_COMMON_DIR must be an absolute path".into(),
                ));
            }
            let pin = fs::canonicalize(&pin).unwrap_or(pin);
            if pin != common {
                return Err(refuse(format!(
                    "its git folder {} isn't the trusted one {}",
                    common.display(),
                    pin.display()
                )));
            }
            true
        }
    };
    // The launcher and the MCP server may pin the worktree itself: a
    // folder whose `.git` was removed can't then fall through to another.
    let worktree_pinned = &trust.worktree;
    // Either pin makes the stricter rules apply (a worktree pinned alone
    // still refuses a `.git` reaching the common dir).
    let pinned = common_pinned || worktree_pinned.is_some();
    if let Some(pin) = worktree_pinned {
        let pin = pin.clone();
        if !pin.is_absolute() {
            return Err(refuse(
                "$MDKG_TRUSTED_WORKTREE must be an absolute path".into(),
            ));
        }
        let pin = fs::canonicalize(&pin).unwrap_or(pin);
        if pin != top {
            return Err(refuse(format!(
                "git places it in the worktree {}, not the trusted one {}",
                top.display(),
                pin.display()
            )));
        }
    }
    let empty_tree = match format.as_str() {
        "sha1" => EMPTY_TREE_SHA1,
        "sha256" => EMPTY_TREE_SHA256,
        other => return Err(refuse(format!("unknown object format {other}"))),
    };
    let entry = top.join(".git");
    let meta = fs::symlink_metadata(&entry)
        .map_err(|e| refuse(format!("no .git in {} ({e})", top.display())))?;
    let kind = meta.file_type();
    let trusted = if git_dir == common {
        if kind.is_dir() || kind.is_symlink() {
            (kind.is_dir() || !pinned) && fs::canonicalize(&entry).ok() == Some(common.clone())
        } else if kind.is_file() {
            !pinned || common_worktree(&common).as_ref() == Some(&top)
        } else {
            false
        }
    } else if git_dir.parent() == Some(&common.join("worktrees")) {
        if !kind.is_file() {
            return Err(refuse(format!(
                "{} isn't a plain file, as a linked worktree's .git is",
                entry.display()
            )));
        }
        // Git writes the link back absolute, or relative to the git folder
        // (`worktree.useRelativePaths`); only the last part may be a link.
        let back = read_small(&git_dir.join("gitdir"))
            .map_err(|e| refuse(format!("{} has no link back ({e})", git_dir.display())))?;
        let back = git_dir.join(back.trim_end_matches(['\n', '\r']));
        let back = back
            .parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .zip(back.file_name())
            .map(|(p, name)| p.join(name));
        if back.as_ref() != Some(&entry) {
            return Err(refuse(format!(
                "its git folder {} belongs to the worktree at {} (moved without `git worktree \
                 repair`, or a .git copied from another worktree)",
                git_dir.display(),
                back.as_deref()
                    .and_then(Path::parent)
                    .unwrap_or(Path::new("?"))
                    .display()
            )));
        }
        true
    } else {
        false
    };
    if !trusted {
        return Err(refuse(format!(
            "its .git reaches {}, which isn't a worktree of {}{}",
            git_dir.display(),
            common.display(),
            if pinned { " this command may use" } else { "" }
        )));
    }
    // A folder inside another worktree of this repository (one whose own
    // `.git` was removed) would act on the worktree git found above it.
    // Read from the worktrees' own records, which an agent can rewrite:
    // `$MDKG_TRUSTED_WORKTREE` is what makes this certain.
    if dir != top {
        for (_, other) in linked_worktrees(&common) {
            let Some(other) = other else { continue };
            if other != top && other.starts_with(&top) && dir.starts_with(&other) {
                return Err(refuse(format!(
                    "it's inside the worktree {}, whose .git is missing or unusable",
                    other.display()
                )));
            }
        }
    }
    Ok(Checkout {
        top_id: status::top_identity(&top)?,
        top,
        git_dir,
        common,
        empty_tree,
        pinned,
    })
}

/// An object's identity, as `cat-file` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub oid: String,
    pub kind: String,
    pub size: u64,
}

/// One entry of a tree object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// The mode as git writes it (`100644`, `100755`, `120000`, `40000`,
    /// `160000`).
    pub mode: String,
    /// The name, as bytes: git doesn't require UTF-8.
    pub name: Vec<u8>,
    pub oid: String,
}

/// A worktree's object reads, for a command or a turn: in-process
/// through gix, starting no `git` (the architecture boundary rule,
/// 2026-11-12). A SHA-256 repository, which this build's gix doesn't read,
/// gets one long-lived `git cat-file --batch-command` instead ([`CatFile`]).
/// An object can't change, so nothing it reads goes stale; its worktree is
/// found through [`checkout_for`], the read cache, so a caller that writes
/// checks again before writing ([`ready_to_write`]).
///
/// An object is named by its full id, or as `git rev-parse` reads a name
/// (`<commit>:<path>`); a name with a newline or NUL is refused, so walk
/// trees by each entry's id.
#[derive(Debug)]
pub struct ObjectReader {
    backend: Backend,
}

#[derive(Debug)]
enum Backend {
    InProcess(Box<objects::Objects>),
    Process(CatFile),
}

impl ObjectReader {
    /// Starts the reader for the worktree `dir` is in.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let checkout = checkout_for(dir)?;
        let backend = match objects::Objects::open(&checkout)? {
            Some(objects) => Backend::InProcess(Box::new(objects)),
            None => Backend::Process(CatFile::open(dir)?),
        };
        Ok(Self { backend })
    }

    /// Whether it reads in-process, starting no `git`.
    pub fn in_process(&self) -> bool {
        matches!(self.backend, Backend::InProcess(_))
    }

    /// An object's identity, or `None` if there's no such object.
    pub fn info(&mut self, object: &str) -> io::Result<Option<ObjectInfo>> {
        checked_name(object)?;
        match &mut self.backend {
            Backend::InProcess(objects) => objects.info(object),
            Backend::Process(cat) => cat.info(object),
        }
    }

    /// An object's identity and contents, or `None` if there's no such
    /// object. One larger than `cap` bytes is an error.
    pub fn contents(
        &mut self,
        object: &str,
        cap: u64,
    ) -> io::Result<Option<(ObjectInfo, Vec<u8>)>> {
        checked_name(object)?;
        match &mut self.backend {
            Backend::InProcess(objects) => objects.contents(object, cap),
            Backend::Process(cat) => cat.contents(object, cap),
        }
    }

    /// A tree's identity and entries, or `None` if there's no such object.
    /// Anything but a tree, or one larger than `cap` bytes, is an error.
    pub fn tree(
        &mut self,
        object: &str,
        cap: u64,
    ) -> io::Result<Option<(ObjectInfo, Vec<TreeEntry>)>> {
        let oid_bytes = match &self.backend {
            Backend::InProcess(objects) => objects.oid_bytes(),
            Backend::Process(cat) => cat.oid_bytes,
        };
        let Some((info, data)) = self.contents(object, cap)? else {
            return Ok(None);
        };
        if info.kind != "tree" {
            return Err(failure(format!(
                "{} is a {}, not a tree",
                info.oid, info.kind
            )));
        }
        let entries = parse_tree(&data, oid_bytes)?;
        Ok(Some((info, entries)))
    }
}

fn checked_name(object: &str) -> io::Result<()> {
    if object.is_empty() || object.contains(['\n', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an object name can't be empty or hold a newline or NUL",
        ));
    }
    Ok(())
}

impl CatFile {
    fn request<T>(
        &mut self,
        verb: &str,
        object: &str,
        body: impl FnOnce(&mut Self, ObjectInfo) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        if object.is_empty() || object.contains(['\n', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an object name can't be empty or hold a newline or NUL",
            ));
        }
        if self.broken {
            return Err(failure("this object reader stopped after an error"));
        }
        self.deadline = Instant::now() + self.limit;
        let answer = self.answer(verb, object, body);
        if answer.is_err() {
            self.stop();
        }
        answer
    }

    /// Waits, until the request's deadline, for more of git's output.
    fn fill(&mut self) -> io::Result<()> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        match self.chunks.recv_timeout(left) {
            Ok(chunk) => {
                self.buf.extend_from_slice(&chunk?);
                Ok(())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("git didn't answer within {} ms", self.limit.as_millis()),
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(failure("cat-file stopped")),
        }
    }
}

/// A tree object's entries: `<mode> <name>\0<oid bytes>`, repeated.
fn parse_tree(data: &[u8], oid_bytes: usize) -> io::Result<Vec<TreeEntry>> {
    let bad = || failure("a tree object can't be read");
    let mut entries = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ').ok_or_else(bad)?;
        let mode = std::str::from_utf8(&rest[..space]).map_err(|_| bad())?;
        if mode.is_empty() || !mode.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        rest = &rest[space + 1..];
        let nul = rest.iter().position(|&b| b == 0).ok_or_else(bad)?;
        let name = rest[..nul].to_vec();
        rest = &rest[nul + 1..];
        if name.is_empty() || rest.len() < oid_bytes {
            return Err(bad());
        }
        let oid = rest[..oid_bytes]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        rest = &rest[oid_bytes..];
        entries.push(TreeEntry {
            mode: mode.to_string(),
            name,
            oid,
        });
    }
    Ok(entries)
}

/// The repository's linked worktrees: each one's git folder, and its top
/// folder as its `gitdir` file names it (canonical), read directly so a
/// FIFO or a damaged record in one worktree's folder can't stall or fail
/// another's commands (an unreadable one is left without a top).
fn linked_worktrees(common: &Path) -> Vec<(PathBuf, Option<PathBuf>)> {
    let Ok(entries) = fs::read_dir(common.join("worktrees")) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| {
            let admin = e.path();
            let top = read_small(&admin.join("gitdir")).ok().and_then(|back| {
                let back = admin.join(back.trim_end_matches(['\n', '\r']));
                back.parent().and_then(|p| fs::canonicalize(p).ok())
            });
            (admin, top)
        })
        .collect()
}

/// Whether `top` really is the worktree the git folder `admin` records:
/// its `.git` is a plain file whose `gitdir:` names `admin` back (an agent
/// can rewrite its own record to claim any folder).
fn links_back(top: &Path, admin: &Path) -> bool {
    let entry = top.join(".git");
    if !fs::symlink_metadata(&entry).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(text) = read_small(&entry) else {
        return false;
    };
    let Some(target) = text.trim_end_matches(['\n', '\r']).strip_prefix("gitdir: ") else {
        return false;
    };
    let named = fs::canonicalize(top.join(target)).ok();
    named.is_some() && named == fs::canonicalize(admin).ok()
}

/// The branch work settles on: the request's explicit override (or the
/// invoking CLI's `$MDKG_MAIN_REF` outside a request), then `mdkg.mainRef` in
/// the repository's own config (never a worktree's `config.worktree`,
/// which an agent can write), then `main`; as a branch name, without
/// `refs/heads/`.
pub fn main_ref(dir: &Path) -> String {
    main_ref_named(dir, main_ref_override())
}

/// [`main_ref`] with the caller's `MDKG_MAIN_REF` passed in rather than
/// read from this process: for an in-process caller whose environment
/// isn't the host's.
pub fn main_ref_named(dir: &Path, named: Option<String>) -> String {
    branch_name(named.or_else(|| configured_main(dir)))
}

/// The branch work settles on as the repository's own config names it:
/// `mdkg.mainRef`, then `main`, never `$MDKG_MAIN_REF`. For checks that
/// guard a protected branch, which the environment mustn't redirect.
pub fn configured_main_ref(dir: &Path) -> String {
    branch_name(configured_main(dir))
}

/// The code base's ref, as a full ref name, from the repository's own
/// config (never a worktree's, never the environment): `mdkg.mainRef`,
/// else `main`, in graph-ref mode (`mdkg.graph.ref` set) too. A full name
/// is taken as it is; a bare name is the local branch, or the
/// remote-tracking ref of that name when only it exists.
pub fn code_main_ref(dir: &Path) -> io::Result<String> {
    let checkout = checkout_for(dir)?;
    refs::main_ref_name(common_config(&checkout.common, "mdkg.mainRef"), |name| {
        refs::ref_exists(dir, name)
    })
}

fn configured_main(dir: &Path) -> Option<String> {
    checkout_for(dir)
        .ok()
        .and_then(|c| common_config(&c.common, "mdkg.mainRef"))
}

fn branch_name(name: Option<String>) -> String {
    let name = name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "main".into());
    let name = name.trim();
    name.strip_prefix("refs/heads/").unwrap_or(name).to_string()
}

/// `mdkg.leaseScope` in the repository's own config (never a worktree's
/// `config.worktree`, which an agent can write), trimmed, when set: where
/// this clone's path leases hold, without a tracked change.
pub fn lease_scope(dir: &Path) -> Option<String> {
    checkout_for(dir)
        .ok()
        .and_then(|c| common_config(&c.common, "mdkg.leaseScope"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The largest config file the value cache reads to look for includes.
const KEPT_CONFIG_LIMIT: u64 = 1 << 20;

/// A value from the repository's own config file only, kept while that
/// file is unchanged. Includes aren't followed (`git config --file` doesn't
/// follow them either), so that file's stamp is all a value depends on.
fn common_config(common: &Path, key: &str) -> Option<String> {
    let file = common.join("config");
    let paths = read_capped(&file, KEPT_CONFIG_LIMIT + 1)
        .ok()
        .filter(|text| text.len() as u64 <= KEPT_CONFIG_LIMIT)
        .map(|_| vec![file]);
    let key_ = ValueKey::Config {
        common: common.to_path_buf(),
        key: key.to_string(),
    };
    cached_value(key_, common, paths, || read_common_config(common, key))
}

/// The value, and whether it was read (parsed in-process; for a config
/// over the size limit, `git config --file --get` exits 0, or 1 for a key
/// that isn't set): one that couldn't be read answers nothing to keep.
fn read_common_config(common: &Path, key: &str) -> (Option<String>, bool) {
    if let Ok(bytes) = read_capped(&common.join("config"), KEPT_CONFIG_LIMIT + 1)
        && bytes.len() as u64 <= KEPT_CONFIG_LIMIT
    {
        let Ok(list) = parse_config_snapshot(common, &bytes) else {
            return (None, false);
        };
        return match snapshot_value(&list, key) {
            Ok(value) => (value, true),
            Err(_) => (None, false),
        };
    }
    let mut c = hardened(common);
    c.args(["config", "--file"])
        .arg(common.join("config"))
        .args(["--get", key]);
    let Ok(out) = run(c, None) else {
        return (None, false);
    };
    match out.status.code() {
        Some(0) => match String::from_utf8(out.stdout) {
            Ok(v) => (Some(v.trim_end_matches(['\n', '\r']).to_string()), true),
            Err(_) => (None, false),
        },
        Some(1) => (None, true),
        _ => (None, false),
    }
}

/// One key in the common config alone, sharing the complete parsed snapshot
/// with graph selection and ref-storage checks. Includes are never followed.
pub fn own_config_value(common: &Path, key: &str) -> io::Result<Option<String>> {
    let bytes = read_ref_config(&common.join("config"))?;
    if bytes.len() as u64 > REF_CONFIG_LIMIT {
        return Err(failure("repository config exceeds its size limit"));
    }
    let list = parse_config_snapshot(common, &bytes)?;
    snapshot_value(&list, key)
}

/// Every value of one key in the common config alone, in the order the
/// file sets them (`git config --file <common>/config --get-all`), read
/// in-process like [`own_config_value`]: none when it's unset. Includes
/// are never followed.
pub fn own_config_values(common: &Path, key: &str) -> io::Result<Vec<String>> {
    let bytes = read_ref_config(&common.join("config"))?;
    if bytes.len() as u64 > REF_CONFIG_LIMIT {
        return Err(failure("repository config exceeds its size limit"));
    }
    let list = parse_config_snapshot(common, &bytes)?;
    snapshot_values(&list, key)
}

/// One key in a worktree's own `config.worktree` (in `git_dir`, that
/// worktree's git folder), read in-process like [`own_config_value`];
/// `None` when there's no such file. Includes are never followed.
pub fn worktree_config_value(git_dir: &Path, key: &str) -> io::Result<Option<String>> {
    let bytes = match read_ref_config(&git_dir.join("config.worktree")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if bytes.len() as u64 > REF_CONFIG_LIMIT {
        return Err(failure("worktree config exceeds its size limit"));
    }
    let list = parse_config_snapshot(git_dir, &bytes)?;
    snapshot_value(&list, key)
}

/// The keys the common config file alone sets, as `git config --file
/// <common>/config --no-includes --name-only --list` names them (section
/// and key names lowercased, a quoted subsection as written), read
/// in-process.
pub fn own_config_keys(common: &Path) -> io::Result<Vec<String>> {
    Ok(config::own_entries(common)?
        .into_iter()
        .map(|(key, _)| key)
        .collect())
}

fn snapshot_value(list: &[u8], key: &str) -> io::Result<Option<String>> {
    snapshot_raw(list, key)
        .next_back()
        .map(value_text)
        .transpose()
}

/// Every value `key` has in a parsed snapshot, in order: the last is the
/// one `--get` gives.
fn snapshot_values(list: &[u8], key: &str) -> io::Result<Vec<String>> {
    snapshot_raw(list, key).map(value_text).collect()
}

/// The raw values of `key` in a parsed snapshot, in order.
fn snapshot_raw<'a>(list: &'a [u8], key: &str) -> impl DoubleEndedIterator<Item = &'a [u8]> {
    // Canonical as git's `git_config_parse_key` makes it: the section and
    // the name lowercased, a subsection between them kept as written.
    let (first, last) = (key.find('.').unwrap_or(0), key.rfind('.').unwrap_or(0));
    let key = if first < last {
        let (section, name) = (&key[..first], &key[last..]);
        [
            &section.to_ascii_lowercase(),
            &key[first..last],
            &name.to_ascii_lowercase(),
        ]
        .concat()
    } else {
        key.to_ascii_lowercase()
    }
    .into_bytes();
    list.split(|b| *b == 0).filter_map(move |entry| {
        let at = entry
            .iter()
            .position(|b| *b == b'\n')
            .unwrap_or(entry.len());
        (entry[..at] == *key).then(|| entry.get(at + 1..).unwrap_or_default())
    })
}

fn value_text(value: &[u8]) -> io::Result<String> {
    String::from_utf8(value.to_vec())
        .map(|v| v.trim_end_matches(['\n', '\r']).to_string())
        .map_err(|_| failure("repository config value is not UTF-8"))
}

/// Ref guards need file-backed refs. `common` must already be the caller's
/// trusted common directory; this does not establish repository identity.
///
/// Git 2.41 lacks `rev-parse --show-ref-format`. Parse only a bounded snapshot
/// of common/config, with includes disabled and no global or worktree config.
/// Only a successful complete parse with no refStorage key defaults to files.
/// Every explicit value must be exactly `files`, even in duplicate entries.
/// The config itself must be a regular file, never a symlink.
pub fn require_files_ref_storage(common: &Path) -> io::Result<()> {
    ref_storage_config_with(common, true)
}

/// Config snapshots git has parsed in this process, with its listing: the
/// listing depends on the bytes alone (no repository, global, system or
/// included config is read), so the same bytes are parsed once. Cleared by
/// [`fresh_reads`]; a handful at most are kept.
static PARSED: Mutex<Vec<(Vec<u8>, Vec<u8>)>> = Mutex::new(Vec::new());

const PARSED_KEPT: usize = 8;

fn parsed_listing(bytes: &[u8]) -> Option<Vec<u8>> {
    PARSED
        .lock()
        .ok()?
        .iter()
        .find(|(b, _)| b == bytes)
        .map(|(_, listing)| listing.clone())
}

fn keep_listing(bytes: &[u8], listing: &[u8]) {
    if let Ok(mut list) = PARSED.lock() {
        list.retain(|(b, _)| b != bytes);
        if list.len() >= PARSED_KEPT {
            list.remove(0);
        }
        list.push((bytes.to_vec(), listing.to_vec()));
    }
}

const REF_CONFIG_LIMIT: u64 = 1 << 20;

fn read_ref_config(path: &Path) -> io::Result<Vec<u8>> {
    config::read_regular(path, REF_CONFIG_LIMIT + 1)
}

/// Parses a config file's snapshot, as `git config --list --null` gives
/// it, in-process ([`config::listing`]): no repository, global, system or
/// included config is read, and no git starts. `dir` is unused, kept for
/// callers that name the folder the snapshot belongs to. Fails closed on
/// any parse error.
pub fn parse_config_snapshot(_dir: &Path, bytes: &[u8]) -> io::Result<Vec<u8>> {
    if let Some(listing) = parsed_listing(bytes) {
        return Ok(listing);
    }
    let listing = config::listing(bytes)?;
    keep_listing(bytes, &listing);
    Ok(listing)
}

#[cfg(test)]
fn ref_storage_config(common: &Path) -> io::Result<()> {
    ref_storage_config_with(common, false)
}

/// [`ref_storage_config`], reusing a listing of the same bytes when `keep`.
fn ref_storage_config_with(common: &Path, keep: bool) -> io::Result<()> {
    if !common.is_absolute() {
        return Err(failure(
            "ref storage needs an absolute trusted common directory",
        ));
    }
    let config = common.join("config");
    let bytes = read_ref_config(&config).map_err(|e| {
        failure(format!(
            "can't read {} for ref storage: {e}",
            config.display()
        ))
    })?;
    if bytes.len() as u64 > REF_CONFIG_LIMIT || bytes.contains(&0) {
        return Err(failure(format!(
            "{} is too large or contains NUL; ref storage can't be verified",
            config.display()
        )));
    }
    // The whole snapshot is parsed (in-process, includes never followed),
    // from the bytes already read, so nothing reopens the file.
    if keep && let Some(listing) = parsed_listing(&bytes) {
        return files_ref_storage(&listing);
    }
    let listing = config::listing(&bytes).map_err(|_| {
        failure(format!(
            "{} couldn't be parsed; ref storage can't be verified",
            config.display()
        ))
    })?;
    if keep {
        keep_listing(&bytes, &listing);
    }
    files_ref_storage(&listing)
}

fn files_ref_storage(list: &[u8]) -> io::Result<()> {
    if list.is_empty() {
        return Ok(());
    }
    let list = list
        .strip_suffix(&[0])
        .ok_or_else(|| failure("git returned an incomplete ref-storage config listing"))?;
    for entry in list.split(|b| *b == 0) {
        let (key, value) = match entry.iter().position(|b| *b == b'\n') {
            Some(i) => (&entry[..i], &entry[i + 1..]),
            None => (entry, &[][..]),
        };
        if key.is_empty() {
            return Err(failure(
                "git returned an invalid ref-storage config listing",
            ));
        }
        if key == b"extensions.refstorage" && value != b"files" {
            return Err(failure(
                "the repository must use files ref storage; other or ambiguous formats are refused",
            ));
        }
    }
    Ok(())
}

/// The ref a HEAD file names (`ref: refs/heads/x`), if it names one.
fn head_ref(git_dir: &Path) -> io::Result<Option<String>> {
    Ok(ref_file(&git_dir.join("HEAD"), 4096)?
        .and_then(|text| text.trim_end().strip_prefix("ref: ").map(str::to_string)))
}

/// A ref-name file's text: none when it's missing; any other trouble
/// (too long, not a regular file) is an error, so a held branch is never
/// dropped unseen.
fn ref_file(path: &Path, cap: u64) -> io::Result<Option<String>> {
    match read_ref_names(path, cap) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failure(format!("{} can't be read: {e}", path.display()))),
    }
}

/// The branches a worktree holds, as git's own guard counts them: the one
/// HEAD names, one being bisected (`BISECT_START`, a bare name), one being
/// rebased (`rebase-merge/head-name`, `rebase-apply/head-name`), whose
/// HEAD is detached meanwhile, and those a `rebase --update-refs` will
/// move (`rebase-merge/update-refs`: a ref, then its old and new values).
/// A list too long to read whole fails closed.
fn held_refs(git_dir: &Path) -> io::Result<Vec<String>> {
    let mut held: Vec<String> = head_ref(git_dir)?.into_iter().collect();
    if let Some(name) = ref_file(&git_dir.join("BISECT_START"), 4096)? {
        let name = name.trim();
        if !name.is_empty() {
            held.push(if name.starts_with("refs/") {
                name.to_string()
            } else {
                format!("refs/heads/{name}")
            });
        }
    }
    for state in ["rebase-merge", "rebase-apply"] {
        if let Some(name) = ref_file(&git_dir.join(state).join("head-name"), 4096)? {
            let name = name.trim();
            if name.starts_with("refs/") {
                held.push(name.to_string());
            }
        }
    }
    const CAP: u64 = 1 << 20;
    // No list is no rebase; one that can't be read, or read whole, refuses.
    let list = ref_file(&git_dir.join("rebase-merge").join("update-refs"), CAP)?;
    if let Some(list) = list {
        held.extend(
            list.lines()
                .step_by(3)
                .map(str::trim)
                .filter(|r| r.starts_with("refs/"))
                .map(str::to_string),
        );
    }
    Ok(held)
}

/// Before staging, committing or merging: checks the worktree again (what
/// config defines may have changed since), and refuses where a rewritten
/// HEAD would land the work: a ref that isn't a branch (a tag), a branch
/// another worktree has checked out, and, when the repository is pinned
/// (the launcher, the MCP server), main from a linked worktree. A HEAD
/// rewritten after this check remains a race; guarding the later update
/// requires `update-ref` with the expected old value.
pub fn ready_to_write(worktree: &Path) -> io::Result<()> {
    let checkout = check_worktree(worktree)?;
    // What's written next changes refs or config: read them again after.
    forget_values(&checkout.common);
    let refuse = |why: String| failure(format!("{}: {why}", worktree.display()));
    let out = command(worktree)
        .args(["symbolic-ref", "-q", "HEAD"])
        .run(None)?;
    let mine = match out.status.code() {
        Some(0) => line(out.stdout)?,
        // Detached: a commit moves no ref.
        Some(1) => return Ok(()),
        _ => {
            return Err(refuse(format!(
                "its HEAD can't be read: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    };
    let Some(branch) = mine.strip_prefix("refs/heads/") else {
        return Err(refuse(format!(
            "its HEAD names {mine}, which isn't a branch"
        )));
    };
    // A disk can fold Unicode names (APFS: `taſk` is `task`, decomposed
    // `é` is `é`) whatever the config says, and no crate here normalizes
    // them: branch names must be ASCII, on every disk (orchestrator,
    // 2026-10-21).
    let ascii_only = |name: &str| -> io::Result<()> {
        if name.is_ascii() {
            Ok(())
        } else {
            Err(refuse(format!(
                "branch names must be ASCII; {name} isn't (rename it with git)"
            )))
        }
    };
    ascii_only(branch)?;
    // Other worktrees' HEADs are read from their files below, which the
    // reftable format leaves as stubs.
    require_files_ref_storage(&checkout.common)?;
    // Letter case counts where the disk may fold it: core.ignorecase, or a
    // platform whose disks fold by default (a cloned or moved repository's
    // config can be wrong). Only elsewhere with ignorecase off do
    // `Feature` and `feature` stay apart.
    let folds = common_config(&checkout.common, "core.ignorecase").is_some_and(|v| v == "true")
        || cfg!(any(target_vendor = "apple", target_os = "windows"));
    let same_name = |a: &str, b: &str| a == b || (folds && a.eq_ignore_ascii_case(b));
    // Spelled exactly as git lists it: on a case-insensitive disk
    // `refs/heads/MAIN` would write through to main. When the disk may fold
    // letter case, list `refs/heads/` once so the happy path checks both exact
    // membership, conflicting descendants, and case-colliding siblings in a
    // single git spawn.
    let scope = if folds { "refs/heads/" } else { &mine };
    let listed_raw = git(worktree, &["for-each-ref", "--format=%(refname)", scope])?;
    let (found, listed) = if folds {
        let all = String::from_utf8_lossy(&listed_raw);
        let found = all.lines().any(|r| r == mine)
            && !all.lines().any(|r| {
                r.len() > mine.len()
                    && r.as_bytes()[mine.len()] == b'/'
                    && r.as_bytes()[..mine.len()].eq_ignore_ascii_case(mine.as_bytes())
            });
        if found
            && let Some(other) = all
                .lines()
                .find(|r| *r != mine && r.eq_ignore_ascii_case(&mine))
        {
            return Err(refuse(format!(
                "its branch {branch} collides with {other} on this disk, which doesn't tell \
                 letter case apart (rename one with git)"
            )));
        }
        (found, String::new())
    } else {
        let listed = line(listed_raw)?;
        (listed == mine, listed)
    };
    if !found {
        // Every branch git doesn't list is refused, a branch with no
        // commits yet included: a disk that folds names (APFS folds Unicode
        // case and normalization, `taſk` is `task`) would let a look-alike
        // that git lists nowhere write through to another branch.
        let stored = if listed.is_empty() {
            let args = [
                "for-each-ref",
                "--ignore-case",
                "--format=%(refname)",
                &mine,
            ];
            line(git(worktree, &args)?)?
        } else {
            listed
        };
        let hint = match stored.lines().count() {
            // ASCII and listed in no case: truly a branch with no commits.
            0 => " (a branch with no commits yet needs a commit first, made with git)".to_string(),
            1 => format!(" ({stored}; rename the branch to match)"),
            _ => String::new(),
        };
        return Err(refuse(format!(
            "its HEAD names {mine}, which isn't a branch spelled as git lists it{hint}"
        )));
    }
    let main = main_ref(worktree);
    ascii_only(&main)?;
    if checkout.pinned && same_name(branch, &main) {
        return Err(refuse(format!(
            "its HEAD is on {branch}, the branch work settles on, which the launcher's and \
             the MCP server's commands never commit to directly"
        )));
    }
    // Every other worktree's HEAD: each linked one's, and the main
    // checkout's unless the repository is bare (git's own rule).
    let linked = checkout.git_dir != checkout.common;
    let mut others: Vec<PathBuf> = linked_worktrees(&checkout.common)
        .into_iter()
        .map(|(admin, _)| admin)
        .filter(|admin| fs::canonicalize(admin).ok().as_ref() != Some(&checkout.git_dir))
        .collect();
    let bare = common_config(&checkout.common, "core.bare").is_some_and(|v| v == "true");
    if linked && !bare {
        others.push(checkout.common.clone());
    }
    let mut held = Vec::new();
    for admin in &others {
        for r in held_refs(admin).map_err(|e| refuse(e.to_string()))? {
            let name = r.strip_prefix("refs/heads/").unwrap_or(&r);
            if !name.is_ascii() {
                let holder = if *admin == checkout.common {
                    "the main checkout".to_string()
                } else {
                    format!(
                        "the worktree {}",
                        admin.file_name().unwrap_or_default().to_string_lossy()
                    )
                };
                return Err(refuse(format!(
                    "branch names must be ASCII; {name}, held by {holder}, isn't (rename it \
                     with git there)"
                )));
            }
            held.push(r);
        }
    }
    if held.iter().any(|r| same_name(r, &mine)) {
        return Err(refuse(format!(
            "its branch {branch} is checked out, bisected or rebased in another worktree"
        )));
    }
    Ok(())
}

/// The common dir's `core.worktree` (a submodule's), resolved against it.
fn worktree_setting(common: &Path) -> Option<PathBuf> {
    let value = common_config(common, "core.worktree")?;
    fs::canonicalize(common.join(value)).ok()
}

/// Runs git in `dir` and returns its stdout.
fn git(dir: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let out = command(dir).args(args).run(None)?;
    if !out.status.success() {
        return Err(failure(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

fn line(bytes: Vec<u8>) -> io::Result<String> {
    String::from_utf8(bytes)
        .map(|s| s.trim_end().to_string())
        .map_err(|e| failure(e.to_string()))
}

/// The git common directory, shared by every worktree, of the trusted
/// worktree `repo` is in.
pub fn common_dir(repo: &Path) -> io::Result<PathBuf> {
    Ok(checkout_for(repo)?.common)
}

/// The top folder of the worktree `dir` is in, as git finds it, unchecked
/// ([`check_worktree`] checks it).
pub fn toplevel(dir: &Path) -> io::Result<PathBuf> {
    if let Some(found) = discover::locate(dir) {
        return found
            .map(|(_, _, top, _)| top)
            .map_err(|why| failure(format!("{}: {why}", dir.display())));
    }
    let mut c = hardened(dir);
    c.args(["rev-parse", "--show-toplevel"]);
    let out = run(c, None)?;
    if !out.status.success() {
        return Err(failure(format!(
            "git rev-parse --show-toplevel: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    fs::canonicalize(line(out.stdout)?)
}

/// The top folder of every checked-out worktree of the repository, the
/// primary one first, skipping worktrees whose folder is gone. A bare
/// repository's own entry is its git folder, not a checkout, so it's left
/// out.
pub fn worktrees(repo: &Path) -> io::Result<Vec<PathBuf>> {
    // From the records directly, never `git worktree list`, so one
    // worktree's damaged record can't stall another's commands.
    let common = checkout_for(repo)?.common;
    let mut tops = Vec::new();
    if common_config(&common, "core.bare").is_none_or(|v| v != "true") {
        let main = worktree_setting(&common).or_else(|| {
            (common.file_name().is_some_and(|n| n == ".git"))
                .then(|| common.parent().map(Path::to_path_buf))
                .flatten()
        });
        tops.extend(main);
    }
    tops.extend(
        linked_worktrees(&common)
            .into_iter()
            .filter_map(|(admin, top)| top.filter(|t| links_back(t, &admin))),
    );
    Ok(tops)
}

/// The local time zone's offset from UTC in minutes, as git reports it in
/// the committer identity (`+0200`, `-0500`). 0 if git can't say.
pub fn local_offset_minutes(dir: &Path) -> i64 {
    let Ok(ident) = git(dir, &["var", "GIT_COMMITTER_IDENT"]).and_then(line) else {
        return 0;
    };
    let Some(tz) = ident.rsplit(' ').next() else {
        return 0;
    };
    let (sign, digits) = match tz.split_at_checked(1) {
        Some(("+", d)) => (1, d),
        Some(("-", d)) => (-1, d),
        _ => return 0,
    };
    match (
        digits.get(..2).and_then(|h| h.parse::<i64>().ok()),
        digits.get(2..4).and_then(|m| m.parse::<i64>().ok()),
    ) {
        (Some(h), Some(m)) => sign * (h * 60 + m),
        _ => 0,
    }
}

/// Whether `refname` names a commit. A yes is kept while every file git
/// could have resolved it from is unchanged ([`ref_files`]); a no is asked
/// again each time.
pub fn has_ref(repo: &Path, refname: &str) -> bool {
    let Ok(checkout) = checkout_for(repo) else {
        return read_has_ref(repo, refname).unwrap_or(false);
    };
    let key = ValueKey::Ref {
        git_dir: checkout.git_dir.clone(),
        name: refname.to_string(),
        purpose: "has_ref",
    };
    let paths = ref_files(&checkout, refname);
    // Only a found commit is kept: `rev-parse --verify` exits 1 both for
    // a missing ref and for one whose commit can't be read now (an
    // alternate that's away), and the stamps see refs, not objects.
    cached_value(key, &checkout.common, paths, || {
        match read_has_ref(repo, refname) {
            Some(true) => (Some(String::new()), true),
            _ => (None, false),
        }
    })
    .is_some()
}

/// What `read` answers about the ref `name` in the worktree `repo` is in,
/// kept as [`has_ref`]'s answers are: while every file git could resolve
/// the name from is unchanged ([`ref_files`]), until [`fresh_reads`] or
/// [`ready_to_write`]. Only an `Ok` answer is kept; an error is read again
/// next time. `purpose` names what `read` reads, so two readers of one
/// ref never share an answer. A caller whose read depends on anything but
/// the ref (the objects it names aside) must not use this.
pub fn cached_ref<E>(
    repo: &Path,
    name: &str,
    purpose: &'static str,
    read: impl FnOnce() -> Result<String, E>,
) -> Result<String, E> {
    let Ok(checkout) = checkout_for(repo) else {
        return read();
    };
    let key = ValueKey::Ref {
        git_dir: checkout.git_dir.clone(),
        name: name.to_string(),
        purpose,
    };
    let paths = ref_files(&checkout, name);
    if paths.is_some()
        && let Some(Some(value)) = kept_value(&key)
    {
        return Ok(value);
    }
    let stamps = paths.and_then(stamps_of);
    let answer = read();
    if let (Ok(value), Some(stamps)) = (&answer, stamps) {
        keep_value(key, &checkout.common, stamps, Some(value.clone()));
    }
    answer
}

/// Every file git could resolve `name` from in this worktree: its HEAD,
/// the packed refs, and the loose ref each of git's lookup rules names, in
/// the worktree's git folder and the common one, with the ref a symbolic
/// one among them leads to. `None` (nothing is kept) for anything but a
/// plain ref name: an object name, an expression, a name all of hex
/// digits, a symbolic ref leading to another, or reftable storage.
fn ref_files(checkout: &Checkout, name: &str) -> Option<Vec<PathBuf>> {
    let plain = |name: &str| {
        (1..=200).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
            && !name.starts_with(['-', '/', '.'])
            && !name.ends_with(['/', '.'])
            && !name.contains("..")
            && !name.contains("//")
            && !name.contains("/.")
            && !name.bytes().all(|b| b.is_ascii_hexdigit())
            // Another worktree's refs, resolved through its own git folder
            // (or the primary's `<common>/HEAD`), which isn't stamped.
            && !name.starts_with("main-worktree/")
            && !name.starts_with("worktrees/")
    };
    if !plain(name) || fs::symlink_metadata(checkout.common.join("reftable")).is_ok() {
        return None;
    }
    let dirs = [&checkout.git_dir, &checkout.common];
    let named = |name: &str| -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for rule in ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
            for dir in dirs {
                paths.push(dir.join(format!("{rule}{name}")));
            }
        }
        for dir in dirs {
            paths.push(dir.join(format!("refs/remotes/{name}/HEAD")));
        }
        paths
    };
    let mut paths = vec![
        checkout.git_dir.join("HEAD"),
        checkout.common.join("packed-refs"),
    ];
    paths.extend(named(name));
    // A symbolic ref leads to another: that one's files too, one step.
    let mut led = Vec::new();
    for path in &paths {
        let Some(target) = symbolic_target(path)? else {
            continue;
        };
        if !target.starts_with("refs/") || !plain(&target) {
            return None;
        }
        for dir in dirs {
            let file = dir.join(&target);
            if symbolic_target(&file)?.is_some() {
                return None;
            }
            led.push(file);
        }
    }
    paths.extend(led);
    Some(paths)
}

/// The ref a symbolic ref file names (`ref: refs/heads/x`): `Some(None)`
/// when `path` is missing, a folder, or a ref naming a commit, and `None`
/// when it can't be told (a link, or a file that can't be read whole).
fn symbolic_target(path: &Path) -> Option<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Some(None),
        Ok(m) if m.is_file() => {
            let text = read_capped(path, 4096).ok()?;
            let text = String::from_utf8(text).ok()?;
            Some(
                text.trim_end()
                    .strip_prefix("ref: ")
                    .map(|t| t.trim().to_string()),
            )
        }
        Ok(_) => None,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

/// Whether `refname` names a commit, as git answers (`rev-parse --verify
/// --quiet` exits 0 or 1), read in-process ([`rev_verify`]); `None` when
/// it can't be told (a ref that can't be read, or git failing otherwise).
fn read_has_ref(repo: &Path, refname: &str) -> Option<bool> {
    #[cfg(test)]
    read_cache_tests::HAS_REF_READS.with(|n| n.set(n.get() + 1));
    rev_verify(repo, &format!("{refname}^{{commit}}"))
        .ok()
        .map(|found| found.is_some())
}

#[cfg(test)]
mod ref_storage_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("mdkg-ref-storage-{}-{id}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(fs::canonicalize(dir).unwrap())
        }

        fn config(&self, bytes: impl AsRef<[u8]>) {
            fs::write(self.0.join("config"), bytes).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn child_passed_once(out: std::process::Output) {
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("test result: ok. 1 passed; 0 failed;"),
            "child did not execute exactly one test: {out:?}"
        );
    }

    #[test]
    fn ref_storage_accepts_absence_and_only_explicit_files() {
        let dir = Scratch::new();
        for body in [
            "",
            "[core]\n bare\n",
            "[Extensions]\n refStorage = files\n",
            "[extensions]\n refStorage = files\n refStorage = files\n",
        ] {
            dir.config(body);
            require_files_ref_storage(&dir.0).unwrap();
        }
    }

    #[test]
    fn ref_storage_refuses_unsupported_and_ambiguous_values() {
        let dir = Scratch::new();
        for value in [
            "reftable",
            "unknown",
            "",
            "FILES",
            "\"files \"",
            "\"files\\n\"",
            "files\n refStorage = reftable",
            "reftable\n refStorage = files",
        ] {
            dir.config(format!("[extensions]\n refStorage = {value}\n"));
            assert!(require_files_ref_storage(&dir.0).is_err(), "{value:?}");
        }
        dir.config("[extensions]\n refStorage\n");
        assert!(require_files_ref_storage(&dir.0).is_err());
    }

    #[test]
    fn ref_storage_ignores_includes_and_other_config_scopes() {
        let dir = Scratch::new();
        crate::test_git::init(&dir.0, "main");
        let common = dir.0.join(".git");
        let mut config = fs::read_to_string(common.join("config")).unwrap();
        config.push_str("[extensions]\nworktreeConfig = true\n");
        fs::write(common.join("config"), &config).unwrap();
        let other = common.join("other.cfg");
        fs::write(&other, "[extensions]\nrefStorage = reftable\n[malformed\n").unwrap();
        fs::write(
            common.join("config.worktree"),
            "[extensions]\nrefStorage = reftable\n",
        )
        .unwrap();
        // Prove the conflicting worktree config is active for an ordinary read.
        let lookup = hardened(&dir.0)
            .args(["config", "--get", "extensions.refStorage"])
            .output()
            .unwrap();
        assert!(lookup.status.success(), "{lookup:?}");
        assert_eq!(lookup.stdout, b"reftable\n");
        config
            .push_str("[include]\npath = other.cfg\n[includeIf \"gitdir:**\"]\npath = other.cfg\n");
        fs::write(common.join("config"), config).unwrap();
        ref_storage_config(&common).unwrap();
    }

    #[test]
    fn ref_storage_ignores_inherited_config_environment() {
        const PROBE: &str = "MDKG_REF_STORAGE_CONFIG_ENV_TEST";
        if std::env::var_os(PROBE).is_some() {
            assert_eq!(
                std::env::var("GIT_CONFIG_KEY_0").unwrap(),
                "extensions.refStorage"
            );
            assert_eq!(std::env::var("GIT_CONFIG_VALUE_0").unwrap(), "reftable");
            let dir = Scratch::new();
            dir.config("");
            // Construct hardened() only after inheriting the hostile values.
            let command = hardened(&dir.0);
            // --file alone could mask valid overrides, so verify removal too.
            for name in ["GIT_CONFIG", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"] {
                assert_eq!(
                    command
                        .get_envs()
                        .find(|(key, _)| *key == std::ffi::OsStr::new(name))
                        .map(|(_, value)| value),
                    Some(None),
                    "{name} must be removed from the inherited environment"
                );
            }
            ref_storage_config(&dir.0).unwrap();
            return;
        }
        for (count, parameters) in [
            ("1", "'extensions.refStorage=reftable'"),
            // Malformed controls also exercise cleanup before Git startup.
            ("not-a-number", "malformed parameters"),
        ] {
            child_passed_once(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "ref_storage_tests::ref_storage_ignores_inherited_config_environment",
                        "--test-threads=1",
                    ])
                    .env(PROBE, "1")
                    .env("GIT_CONFIG", "/nonexistent-mdkg-fixture-config")
                    .env("GIT_CONFIG_PARAMETERS", parameters)
                    .env("GIT_CONFIG_COUNT", count)
                    .env("GIT_CONFIG_KEY_0", "extensions.refStorage")
                    .env("GIT_CONFIG_VALUE_0", "reftable")
                    .output()
                    .unwrap(),
            );
        }
    }

    #[test]
    fn ref_storage_refuses_symlinked_configs_before_spawning_git() {
        let common = Scratch::new();
        let worker = Scratch::new();
        let target = worker.0.join("config");
        let relative = Path::new("..")
            .join(worker.0.file_name().unwrap())
            .join("config");
        for link_target in [&target, &relative] {
            std::os::unix::fs::symlink(link_target, common.0.join("config")).unwrap();
            for body in [
                "",
                "[extensions]\nrefStorage = files\n",
                "[extensions]\nrefStorage = reftable\n",
            ] {
                worker.config(body);
                assert!(
                    require_files_ref_storage(&common.0).is_err(),
                    "followed {link_target:?}"
                );
                let error = ref_storage_config(&common.0).unwrap_err();
                assert!(error.to_string().starts_with("can't read "), "{error}");
                assert_eq!(fs::read_to_string(&target).unwrap(), body);
            }
            fs::remove_file(common.0.join("config")).unwrap();
        }
    }

    #[test]
    fn ref_storage_requires_a_readable_regular_complete_config() {
        let dir = Scratch::new();
        assert!(require_files_ref_storage(&dir.0).is_err(), "missing config");
        let config = dir.0.join("config");
        fs::create_dir(&config).unwrap();
        assert!(
            require_files_ref_storage(&dir.0).is_err(),
            "directory config"
        );
        fs::remove_dir(&config).unwrap();
        dir.config("[core]\nrepositoryformatversion = 0\n");
        fs::set_permissions(&config, fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read mode 000; when access is denied it must not mean absent.
        if fs::File::open(&config).is_err() {
            assert!(
                require_files_ref_storage(&dir.0).is_err(),
                "unreadable config"
            );
        }
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        for body in [
            b"[extensions]\nrefStorage = files\n[malformed\n".to_vec(),
            b"[core]\nbare = false\0\n".to_vec(),
            vec![b' '; REF_CONFIG_LIMIT as usize + 1],
        ] {
            dir.config(body);
            assert!(require_files_ref_storage(&dir.0).is_err());
        }
    }

    #[test]
    fn ref_storage_refuses_a_malformed_listing() {
        for output in [
            b"extensions.refstorage\nfiles".as_slice(),
            b"\0",
            b"core.bare\0\0",
        ] {
            assert!(files_ref_storage(output).is_err());
        }
    }

    #[test]
    fn ref_storage_refuses_a_fifo_without_waiting_for_a_writer() {
        let dir = Scratch::new();
        assert!(
            Command::new("mkfifo")
                .arg(dir.0.join("config"))
                .status()
                .unwrap()
                .success()
        );
        assert!(require_files_ref_storage(&dir.0).is_err());
    }

    #[test]
    fn ref_storage_does_not_accept_partial_pipe_reads() {
        struct FailedRead;
        impl Read for FailedRead {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("fixture pipe failure"))
            }
        }
        // A valid partial record without refStorage must not become success
        // when reading the rest of the listing fails.
        let pipe = io::Cursor::new(b"core.bare\0").chain(FailedRead);
        assert!(children::read_output(Some(Box::new(pipe))).is_err());
    }
}

#[cfg(test)]
mod trust_tests {
    use super::*;

    #[test]
    fn nested_main_ref_inputs_restore_on_return_and_unwind() {
        with_main_ref(Some("outer"), || {
            assert_eq!(main_ref_override().as_deref(), Some("outer"));
            with_main_ref(None, || assert_eq!(main_ref_override(), None));
            assert_eq!(main_ref_override().as_deref(), Some("outer"));
            let _ = std::panic::catch_unwind(|| {
                with_main_ref(Some("inner"), || panic!("test unwind"));
            });
            assert_eq!(main_ref_override().as_deref(), Some("outer"));
        });
    }

    #[test]
    fn main_ref_inputs_are_isolated_between_threads() {
        let threads: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|name| {
                std::thread::spawn(move || {
                    with_main_ref(Some(name), || {
                        assert_eq!(main_ref_override().as_deref(), Some(name));
                    });
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }

    #[test]
    fn nested_request_trust_restores_on_return_and_unwind() {
        let parent = WorktreeTrust {
            common: Some("/parent/common".into()),
            worktree: None,
        };
        with_worktree_trust(&parent, || {
            with_worktree_trust(&WorktreeTrust::default(), || {
                assert_eq!(WorktreeTrust::current(), WorktreeTrust::default());
            });
            assert_eq!(WorktreeTrust::current(), parent);
            let panicked = std::panic::catch_unwind(|| {
                with_worktree_trust(&WorktreeTrust::default(), || panic!("test unwind"));
            });
            assert!(panicked.is_err());
            assert_eq!(WorktreeTrust::current(), parent);
        });
    }

    #[test]
    fn explicit_context_is_thread_local() {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for name in ["/first", "/second"] {
                let barrier = &barrier;
                s.spawn(move || {
                    let trust = WorktreeTrust {
                        common: Some(name.into()),
                        worktree: None,
                    };
                    with_worktree_trust(&trust, || {
                        barrier.wait();
                        assert_eq!(WorktreeTrust::current(), trust);
                    });
                });
            }
        });
    }

    #[test]
    fn a_delegated_child_receives_only_the_request_pins() {
        let mut child = Command::new("unused");
        child.env(TRUSTED_COMMON_DIR_ENV, "/stale");
        child.env(TRUSTED_WORKTREE_ENV, "/stale");
        WorktreeTrust::default().apply_to(&mut child);
        for name in [TRUSTED_COMMON_DIR_ENV, TRUSTED_WORKTREE_ENV] {
            assert_eq!(child.get_envs().find(|(k, _)| *k == name).unwrap().1, None);
        }
        let trust = WorktreeTrust {
            common: Some("/explicit".into()),
            worktree: None,
        };
        trust.apply_to(&mut child);
        assert_eq!(
            child
                .get_envs()
                .find(|(k, _)| *k == TRUSTED_COMMON_DIR_ENV)
                .unwrap()
                .1,
            Some(std::ffi::OsStr::new("/explicit"))
        );
    }
}

#[cfg(test)]
mod bare_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("mdkg-bare-{}-{id}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(fs::canonicalize(dir).unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn env_of<'a>(c: &'a Command, key: &str) -> Option<Option<&'a std::ffi::OsStr>> {
        c.get_envs().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    /// The `GIT_CONFIG_KEY_<n>`/`VALUE_<n>` pairs, in order.
    fn config_env(c: &Command) -> Vec<(String, String)> {
        let n: usize = env_of(c, "GIT_CONFIG_COUNT")
            .flatten()
            .and_then(|v| v.to_str()?.parse().ok())
            .unwrap_or(0);
        (0..n)
            .map(|i| {
                let get = |k: String| {
                    env_of(c, &k)
                        .flatten()
                        .and_then(|v| v.to_str())
                        .unwrap()
                        .to_owned()
                };
                (
                    get(format!("GIT_CONFIG_KEY_{i}")),
                    get(format!("GIT_CONFIG_VALUE_{i}")),
                )
            })
            .collect()
    }

    /// A commit in `repo`, as a refspec pushing it to `refs/heads/x`: git
    /// resolves the refspec before it connects.
    fn commit_refspec(repo: &Path) -> String {
        let tree = bare_command(repo).arg("mktree").run(Some(b"")).unwrap();
        let tree = String::from_utf8(tree.stdout).unwrap();
        let commit = bare_command(repo)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .args(["commit-tree", tree.trim(), "-m", "m"])
            .run(None)
            .unwrap();
        assert!(commit.status.success(), "{commit:?}");
        format!(
            "{}:refs/heads/x",
            String::from_utf8(commit.stdout).unwrap().trim()
        )
    }

    /// Whether git refused `out`'s push for its transport.
    fn transport_refused(out: &std::process::Output) -> bool {
        let err = String::from_utf8_lossy(&out.stderr);
        !out.status.success() && err.contains("transport") && err.contains("not allowed")
    }

    fn bare_repo(s: &Scratch, name: &str) -> PathBuf {
        let dir = s.0.join(name);
        test_git::init_without_identity(&dir, "main", &["--bare"]);
        dir
    }

    #[test]
    fn a_bare_command_keeps_the_hardening_and_has_no_transport() {
        let s = Scratch::new();
        let repo = bare_repo(&s, "r.git");
        let git = bare_command(&repo);
        assert_eq!(
            env_of(&git.command, "GIT_ALLOW_PROTOCOL"),
            Some(Some("none".as_ref()))
        );
        assert_eq!(
            env_of(&git.command, "GIT_NO_LAZY_FETCH"),
            Some(Some("1".as_ref()))
        );
        assert_eq!(env_of(&git.command, "GIT_SSH_COMMAND"), None);
        assert!(
            config_env(&git.command).contains(&("hook.pre-push.enabled".into(), "false".into()))
        );
        // Terra 2 #10767: no system or global config, whatever HOME says.
        assert_eq!(
            env_of(&git.command, "GIT_CONFIG_NOSYSTEM"),
            Some(Some("1".as_ref()))
        );
        assert_eq!(
            env_of(&git.command, "GIT_CONFIG_GLOBAL"),
            Some(Some("/dev/null".as_ref()))
        );
        let home = s.0.join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join(".gitconfig"), "[user]\n\tname = leaked\n").unwrap();
        let leaked = bare_command(&repo)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .args(["config", "--get", "user.name"])
            .run(None)
            .unwrap();
        assert!(!leaked.status.success(), "{leaked:?}");
        assert!(leaked.stdout.is_empty());
        let out = git
            .args(["rev-parse", "--is-bare-repository"])
            .run(None)
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");
        // No transport: a push to a local path is refused.
        let dest = bare_repo(&s, "dest.git");
        let out = bare_command(&repo)
            .args(["push", "--quiet"])
            .arg(&dest)
            .arg(commit_refspec(&repo))
            .run(None)
            .unwrap();
        assert!(transport_refused(&out), "{out:?}");
        // A relative folder runs nothing.
        assert!(
            bare_command(Path::new("r.git"))
                .arg("status")
                .run(None)
                .is_err()
        );
    }

    #[test]
    fn an_ssh_push_allows_ssh_alone_with_s38s_settings() {
        let s = Scratch::new();
        let repo = bare_repo(&s, "r.git");
        let git = bare_command(&repo).ssh_push("ssh -F none");
        let c = &git.command;
        assert_eq!(env_of(c, "GIT_ALLOW_PROTOCOL"), Some(Some("ssh".as_ref())));
        assert_eq!(env_of(c, "GIT_CONFIG_NOSYSTEM"), Some(Some("1".as_ref())));
        assert_eq!(
            env_of(c, "GIT_CONFIG_GLOBAL"),
            Some(Some("/dev/null".as_ref()))
        );
        assert_eq!(
            env_of(c, "GIT_SSH_COMMAND"),
            Some(Some("ssh -F none".as_ref()))
        );
        let config = config_env(c);
        for (k, v) in SSH_PUSH_CONFIG {
            assert!(config.contains(&(k.to_owned(), v.to_owned())), "{k}");
        }
        // The hooks stay off: the push settings come after them.
        assert!(config.contains(&("hook.pre-push.enabled".into(), "false".into())));
        // A local path is still refused: only ssh is a transport.
        let dest = bare_repo(&s, "dest.git");
        let out = bare_command(&repo)
            .ssh_push("false")
            .args(["push", "--quiet"])
            .arg(&dest)
            .arg(commit_refspec(&repo))
            .run(None)
            .unwrap();
        assert!(transport_refused(&out), "{out:?}");
        // An ssh URL runs the given command, and nothing else does.
        let refspec = commit_refspec(&repo);
        let record = s.0.join("ssh-args");
        let fake = s.0.join("fake-ssh");
        fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$@\" > '{}'\nexit 1\n", record.display()),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let out = bare_command(&repo)
            .ssh_push(fake.to_str().unwrap())
            .args([
                "push",
                "--quiet",
                "ssh://git@host.invalid/srv/r.git",
                &refspec,
            ])
            .run(None)
            .unwrap();
        assert!(!out.status.success());
        let args = fs::read_to_string(&record).unwrap();
        assert!(args.contains("git@host.invalid"), "{args}");
        assert!(args.contains("git-receive-pack"), "{args}");
    }

    #[test]
    fn a_source_fetch_runs_ssh_in_batch_mode_whatever_the_user_set() {
        use std::ffi::OsStr;
        let o = |s: &'static str| Some(OsStr::new(s));
        let batch = "-o BatchMode=yes -o ConnectTimeout=15";
        assert_eq!(
            source_ssh_command(None, None, None).as_deref(),
            Some(format!("ssh {batch}").as_str())
        );
        assert_eq!(
            source_ssh_command(o("ssh -i ~/.ssh/deploy"), o("/usr/bin/other"), None).as_deref(),
            Some(format!("ssh -i ~/.ssh/deploy {batch}").as_str())
        );
        assert_eq!(
            source_ssh_command(None, o("/opt/my ssh/ssh"), None).as_deref(),
            Some(format!("'/opt/my ssh/ssh' {batch}").as_str())
        );
        assert_eq!(
            source_ssh_command(None, o("/opt/it's/ssh"), None).as_deref(),
            Some(format!("'/opt/it'\\''s/ssh' {batch}").as_str())
        );
        assert_eq!(
            source_ssh_command(None, o("C:/PuTTY/plink.exe"), None).as_deref(),
            Some("'C:/PuTTY/plink.exe' -batch")
        );
        assert_eq!(
            source_ssh_command(o("wrapper"), None, o("putty")).as_deref(),
            Some("wrapper -batch")
        );
        assert_eq!(source_ssh_command(o("wrapper"), None, o("simple")), None);
        assert_eq!(
            source_ssh_command(o("wrapper"), None, o("auto")).as_deref(),
            Some(format!("wrapper {batch}").as_str())
        );
    }

    #[test]
    fn a_source_fetch_allows_https_ssh_and_file_alone_with_its_checks() {
        let s = Scratch::new();
        let repo = bare_repo(&s, "r.git");
        let git = bare_command(&repo).source_fetch(source::Transports::ALL);
        let c = &git.command;
        assert_eq!(
            env_of(c, "GIT_ALLOW_PROTOCOL"),
            Some(Some("https:ssh:file".as_ref()))
        );
        assert_eq!(env_of(c, "GIT_CONFIG_NOSYSTEM"), Some(Some("1".as_ref())));
        assert_eq!(
            env_of(c, "GIT_CONFIG_GLOBAL"),
            Some(Some("/dev/null".as_ref()))
        );
        assert_eq!(env_of(c, "GIT_TERMINAL_PROMPT"), Some(Some("0".as_ref())));
        let ssh = env_of(c, "GIT_SSH_COMMAND")
            .flatten()
            .map(|v| v.to_string_lossy().into_owned());
        let simple = std::env::var_os("GIT_SSH_VARIANT").is_some_and(|v| v == "simple");
        if !simple {
            let ssh = ssh.expect("an ssh command is set");
            assert!(
                ssh.ends_with("-o BatchMode=yes -o ConnectTimeout=15") || ssh.ends_with(" -batch"),
                "{ssh}"
            );
        }
        let config = config_env(c);
        for (k, v) in SOURCE_FETCH_CONFIG {
            assert!(config.contains(&(k.to_owned(), v.to_owned())), "{k}");
        }
        assert!(config.contains(&("transfer.fsckObjects".into(), "true".into())));
        assert!(config.contains(&("fetch.recurseSubmodules".into(), "no".into())));
        assert!(config.contains(&("fetch.unpackLimit".into(), "1".into())));
        for name in ["https", "ssh", "file"] {
            assert!(config.contains(&(format!("protocol.{name}.allow"), "always".into())));
        }
        // The hooks stay off, and the hooks folder is nowhere.
        assert!(config.contains(&("hook.reference-transaction.enabled".into(), "false".into())));
        assert!(
            c.get_args()
                .any(|a| a == std::ffi::OsStr::new("core.hooksPath=/dev/null"))
        );
        // A local repository fetches; ext:: is refused before it runs.
        let refspec = commit_refspec(&repo);
        let dest = bare_repo(&s, "dest.git");
        let fetch = |allowed: source::Transports| {
            bare_command(&dest)
                .source_fetch(allowed)
                .args(["fetch", "--quiet", "--end-of-options"])
                .arg(&repo)
                .arg(&refspec)
                .run(None)
                .unwrap()
        };
        // A narrowed set refuses a local path; none at all allows nothing.
        let https_only = source::Transports::of_names(["https"]);
        let narrowed = bare_command(&dest).source_fetch(https_only);
        assert_eq!(
            env_of(&narrowed.command, "GIT_ALLOW_PROTOCOL"),
            Some(Some("https".as_ref()))
        );
        assert!(
            !config_env(&narrowed.command)
                .contains(&("protocol.file.allow".into(), "always".into()))
        );
        assert!(!fetch(https_only).status.success());
        let none = bare_command(&dest).source_fetch(source::Transports::of_names([]));
        assert_eq!(
            env_of(&none.command, "GIT_ALLOW_PROTOCOL"),
            Some(Some("none".as_ref()))
        );
        let out = fetch(source::Transports::ALL);
        assert!(out.status.success(), "{out:?}");
        let ran = s.0.join("ext-ran");
        let out = bare_command(&dest)
            .source_fetch(source::Transports::ALL)
            .args(["fetch", "--quiet", "--end-of-options"])
            .arg(format!("ext::sh -c touch% {}", ran.display()))
            .arg(&refspec)
            .run(None)
            .unwrap();
        assert!(!out.status.success());
        assert!(!ran.exists(), "ext:: ran");
    }

    #[test]
    fn an_ssh_push_drops_inherited_git_and_ssh_variables_but_not_its_own() {
        let c = bare_command(Path::new("/r.git")).command;
        let inherited = [
            "GIT_DIR",
            "SSH_AUTH_SOCK",
            "GIT_SSH",
            "GIT_NO_LAZY_FETCH",
            "HOME",
            "PATH",
        ]
        .into_iter()
        .map(std::ffi::OsString::from);
        let dropped = inherited_git_and_ssh(&c, inherited);
        // GIT_DIR is already cleared by the hardening; GIT_NO_LAZY_FETCH is
        // the hardening's own setting and is kept.
        assert_eq!(dropped, ["SSH_AUTH_SOCK", "GIT_SSH"]);
    }

    #[test]
    fn the_existing_commands_are_unchanged() {
        // command(dir) and hardened() still forbid every transport and set
        // no ssh command (orchestrator on #10729: strictly additive).
        let s = Scratch::new();
        let h = hardened(&s.0);
        assert_eq!(
            env_of(&h, "GIT_ALLOW_PROTOCOL"),
            Some(Some("none".as_ref()))
        );
        for key in [
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_NOSYSTEM",
        ] {
            assert_eq!(env_of(&h, key), None, "{key}");
        }
        crate::test_git::init(&s.0, "main");
        let git = command(&s.0);
        assert!(git.refused.is_none(), "{:?}", git.refused);
        assert_eq!(
            env_of(&git.command, "GIT_ALLOW_PROTOCOL"),
            Some(Some("none".as_ref()))
        );
        assert_eq!(env_of(&git.command, "GIT_SSH_COMMAND"), None);
        assert!(
            config_env(&git.command)
                .iter()
                .all(|(k, _)| k.starts_with("hook."))
        );
    }

    /// [`common_command`] (a-flow's ledger reads, A27 rule 5) keeps the
    /// hardening, names the common directory with `--git-dir`, switches off
    /// every event's hooks and those the common config names, and runs
    /// nothing when it can't read which hooks config names (Opus #11512).
    #[test]
    fn a_common_command_pins_the_git_dir_and_switches_off_every_hook() {
        let s = Scratch::new();
        let common = bare_repo(&s, "c.git");
        let set = bare_command(&common)
            .args(["config", "hook.mine.command", "true"])
            .run(None)
            .unwrap();
        assert!(set.status.success(), "{set:?}");
        let git = common_command(&common);
        assert!(git.refused.is_none(), "{:?}", git.refused);
        assert_eq!(
            env_of(&git.command, "GIT_ALLOW_PROTOCOL"),
            Some(Some("none".as_ref()))
        );
        let args: Vec<&std::ffi::OsStr> = git.command.get_args().collect();
        let at = args
            .iter()
            .position(|a| *a == "--git-dir")
            .expect("--git-dir");
        assert_eq!(args.get(at + 1).copied(), Some(common.as_os_str()));
        let config = config_env(&git.command);
        for name in HOOK_EVENTS.iter().copied().chain(["mine"]) {
            assert!(
                config.contains(&(format!("hook.{name}.enabled"), "false".into())),
                "{name}: {config:?}"
            );
        }
        assert!(
            config
                .iter()
                .all(|(k, v)| k.starts_with("hook.") && v == "false"),
            "{config:?}"
        );
        let out = git
            .args(["rev-parse", "--is-bare-repository"])
            .run(None)
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");
        // A common config git can't read: which hooks it names is unknown,
        // so the command is refused and runs nothing.
        fs::write(common.join("config"), "[broken\n").unwrap();
        let git = common_command(&common);
        assert!(git.refused.is_some(), "an unreadable config ran");
        assert!(git.arg("rev-parse").run(None).is_err());
    }
}

#[cfg(test)]
mod read_cache_tests {
    use super::*;

    thread_local! {
        // Count ref reads alone. Another test's fresh_reads can make a
        // revision expression's Git command read the hooks config again.
        pub(super) static HAS_REF_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// Reads that reached git or the repository: git commands and name
    /// lookups, so a kept answer shows as neither.
    fn reads() -> u64 {
        git_runs() + refs::lookups()
    }

    /// The cache is process-wide: these tests take turns with it.
    static SERIAL: Mutex<()> = Mutex::new(());

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn sh(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A repository with one commit and a linked worktree `wt`; returns
    /// the scratch folder and the worktree.
    fn linked() -> (Scratch, PathBuf) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-read-cache-{}-{id}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let repo = dir.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        sh(&repo, &["worktree", "add", "-q", "-b", "side", "../wt"]);
        let wt = dir.join("wt");
        (Scratch(dir), wt)
    }

    /// Points the worktree's record at another folder, as a `.git` file
    /// copied from elsewhere would: a fresh check refuses it.
    fn break_link(wt: &Path) {
        let admin = check_fresh(wt, &WorktreeTrust::default()).unwrap().git_dir;
        fs::write(admin.join("gitdir"), "/elsewhere/.git\n").unwrap();
    }

    fn none() -> WorktreeTrust {
        WorktreeTrust::default()
    }

    /// The hooks `git` switches off by name beyond every event's, sorted.
    fn hooks_off(git: &Git) -> Vec<String> {
        let env = |key: &str| {
            git.command
                .get_envs()
                .find(|(k, _)| *k == key)
                .and_then(|(_, v)| v?.to_str())
                .map(str::to_owned)
        };
        let count: usize = env("GIT_CONFIG_COUNT").unwrap().parse().unwrap();
        let mut names: Vec<String> = (0..count)
            .filter_map(|i| env(&format!("GIT_CONFIG_KEY_{i}")))
            .filter_map(|k| {
                Some(
                    k.strip_prefix("hook.")?
                        .strip_suffix(".enabled")?
                        .to_owned(),
                )
            })
            .filter(|name| !HOOK_EVENTS.contains(&name.as_str()))
            .collect();
        names.sort();
        names
    }

    /// The git runs building one command took, and the command.
    fn built(build: &dyn Fn() -> Git) -> (u64, Git) {
        let before = git_runs();
        let git = build();
        (git_runs() - before, git)
    }

    /// Builds commands until one reads nothing, for up to 5 s: the hooks
    /// answer is kept once the files it depends on are older than the
    /// racy-clean margin ([`racy`]). Another test's `fresh_reads` only
    /// costs another read here, so this holds whatever else runs.
    fn settled(build: &dyn Fn() -> Git) -> Git {
        for _ in 0..200 {
            if let (0, git) = built(build) {
                return git;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the hooks config was read on every build");
    }

    /// The first build after a change reads the config again and switches
    /// off `hooks`; then the answer is kept.
    fn reread(build: &dyn Fn() -> Git, hooks: &[&str]) {
        let (runs, git) = built(build);
        assert!(runs >= 1, "a changed config was kept");
        assert_eq!(hooks_off(&git), hooks);
        assert_eq!(hooks_off(&settled(build)), hooks);
    }

    /// HOOKCACHE R1: the hooks config is read again only when a file it
    /// depends on changes, for a common dir's commands and a worktree's
    /// alike: the repository's config, an include's target (missing at
    /// first), and the HEAD an `includeIf "onbranch:"` tests. A changed
    /// hook is switched off on the next command; a config git can't read
    /// is refused each time, never kept.
    #[test]
    fn the_hooks_config_is_read_again_only_when_a_file_it_depends_on_changes() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            let common = common_dir(&wt).unwrap();
            let repo = common.parent().unwrap().to_path_buf();
            if hooks::system_config(
                &common,
                &config_env(false, &Default::default()),
                &Default::default(),
            )
            .is_none()
            {
                eprintln!("git doesn't name its system config (before 2.42): nothing is kept");
                return;
            }
            let shared = || common_command(&common);
            let own = || command(&wt);
            assert!(hooks_off(&settled(&shared)).is_empty());
            assert!(hooks_off(&settled(&own)).is_empty());

            sh(&wt, &["config", "hook.mine.command", "true"]);
            reread(&shared, &["mine"]);
            reread(&own, &["mine"]);

            // An include whose target doesn't exist yet.
            sh(&wt, &["config", "include.path", "extra.cfg"]);
            reread(&shared, &["mine"]);
            fs::write(
                common.join("extra.cfg"),
                "[hook \"included\"]\n\tcommand = true\n",
            )
            .unwrap();
            reread(&shared, &["included", "mine"]);

            // A branch-conditional include: read again when HEAD moves.
            fs::write(
                common.join("branchy.cfg"),
                "[hook \"branchy\"]\n\tevent = pre-commit\n",
            )
            .unwrap();
            sh(
                &wt,
                &["config", "includeIf.onbranch:other.path", "branchy.cfg"],
            );
            reread(&shared, &["included", "mine"]);
            sh(&repo, &["symbolic-ref", "HEAD", "refs/heads/other"]);
            reread(&shared, &["branchy", "included", "mine"]);

            // A config git can't read is refused, and read again each time.
            let config = fs::read(common.join("config")).unwrap();
            fs::write(common.join("config"), "[broken\n").unwrap();
            for _ in 0..2 {
                let (runs, git) = built(&shared);
                assert_eq!(runs, 1);
                assert!(git.refused.is_some(), "an unreadable config ran");
            }
            fs::write(common.join("config"), config).unwrap();
            reread(&shared, &["branchy", "included", "mine"]);
        });
    }

    /// HOOKCACHE F4: an answer read from a file whose times aren't older
    /// than the read by the racy-clean margin isn't kept, so a same-size
    /// rewrite within one timestamp tick can't go unseen: here the
    /// rewrite keeps the size and the mtime, as a coarse clock would.
    #[test]
    fn a_hooks_answer_read_from_a_racy_file_is_read_again() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            let common = common_dir(&wt).unwrap();
            if hooks::system_config(
                &common,
                &config_env(false, &Default::default()),
                &Default::default(),
            )
            .is_none()
            {
                return;
            }
            let shared = || common_command(&common);
            let extra = common.join("extra.cfg");
            fs::write(&extra, "[hook \"one1\"]\n\tcommand = true\n").unwrap();
            sh(&wt, &["config", "include.path", "extra.cfg"]);
            assert_eq!(hooks_off(&settled(&shared)), ["one1"]);
            // A same-size rewrite in place, its mtime set ahead of every
            // read: racy, so no read of it is kept.
            let ahead = std::time::SystemTime::now() + Duration::from_secs(3_600);
            let rewrite = |text: &str| {
                use std::io::Write as _;
                let mut f = fs::File::options().write(true).open(&extra).unwrap();
                f.write_all(text.as_bytes()).unwrap();
                f.set_modified(ahead).unwrap();
            };
            rewrite("[hook \"two2\"]\n\tcommand = true\n");
            for _ in 0..2 {
                let (runs, git) = built(&shared);
                assert!(runs >= 1, "a racy answer was kept");
                assert_eq!(hooks_off(&git), ["two2"]);
            }
            // Same size and mtime again: still seen.
            rewrite("[hook \"thr3\"]\n\tcommand = true\n");
            assert_eq!(hooks_off(&built(&shared).1), ["thr3"]);
        });
    }

    /// HOOKCACHE F1: an include that's a link (here to `/dev/null`) can't
    /// be stamped, so nothing read through it is kept, and replacing the
    /// link with a config file is seen on the next command.
    #[test]
    fn an_include_through_a_link_is_never_kept() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            let common = common_dir(&wt).unwrap();
            let shared = || common_command(&common);
            let extra = common.join("extra.cfg");
            std::os::unix::fs::symlink("/dev/null", &extra).unwrap();
            sh(&wt, &["config", "include.path", "extra.cfg"]);
            std::thread::sleep(Duration::from_millis(100));
            for _ in 0..2 {
                let (runs, git) = built(&shared);
                assert!(runs >= 1, "an answer read through a link was kept");
                assert!(hooks_off(&git).is_empty());
            }
            fs::remove_file(&extra).unwrap();
            fs::write(&extra, "[hook \"real\"]\n\tcommand = true\n").unwrap();
            reread(&shared, &["real"]);
        });
    }

    /// HOOKCACHE F3: reading which hooks config defines never brings a
    /// config value into mdkg: no credential in a header or a remote's
    /// URL, whatever includes the config has.
    #[test]
    fn reading_the_hooks_config_reads_no_config_value() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            let common = common_dir(&wt).unwrap();
            // Fake credentials, assembled so none is whole in the source.
            let secret = concat!("s3", "cr3t");
            let user = concat!("fake", "user");
            let header = format!("Authorization: Bearer {secret}-token");
            sh(&wt, &["config", "http.extraHeader", &header]);
            let url = format!("https://{user}:{secret}-pass@example.invalid/r");
            sh(&wt, &["config", "remote.o.url", &url]);
            let hook = format!("echo {secret}-hook");
            sh(&wt, &["config", "hook.mine.command", &hook]);
            // HOOKCACHE F9: a subsection's name can hold a URL's
            // credential too.
            let instead = format!("url.https://{user}:{secret}-0@example.invalid/.insteadOf");
            sh(&wt, &["config", &instead, "https://example.invalid/"]);
            sh(&wt, &["config", "branch.side.remote", "o"]);
            sh(&wt, &["config", "include.path", "extra.cfg"]);
            fs::write(
                common.join("extra.cfg"),
                format!(
                    "[credential]\n\thelper = {secret}-helper\n\
                     [credential \"https://{user}:{secret}-1@example.invalid\"]\n\
                     \tusername = {user}\n"
                ),
            )
            .unwrap();
            hooks::tests::READ.with(|r| r.borrow_mut().clear());
            assert_eq!(hooks_off(&built(&|| common_command(&common)).1), ["mine"]);
            // branch_tracked's read of the same config, a tracked branch and
            // an untracked one.
            assert!(branch_tracked(&wt, "side").unwrap());
            assert!(!branch_tracked(&wt, "main").unwrap());
            let reads = hooks::tests::READ.with(|r| r.borrow().clone());
            assert!(reads.len() >= 3, "every read was recorded: {}", reads.len());
            let text = String::from_utf8_lossy(&reads.concat()).into_owned();
            assert!(!text.contains(secret), "{text}");
            assert!(!text.contains(user), "{text}");
            assert!(text.contains("extra.cfg"), "the include's path is read");
            assert!(
                text.contains("branch.side.remote"),
                "the branch's key is read"
            );
        });
    }

    /// HOOKCACHE F8: with refs in reftable, HEAD is a stub a branch switch
    /// leaves as it is, so an `includeIf` keeps nothing, and a hook the
    /// new branch's include defines is switched off on the next command.
    #[test]
    fn a_branch_include_in_a_reftable_repository_is_never_kept() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, _wt) = linked();
        let common = s.0.join("rt.git");
        let made = test_git::try_init_with(&common, "main", &["--bare", "--ref-format=reftable"]);
        if !made.status.success() {
            eprintln!("this git has no reftable: {made:?}");
            return;
        }
        assert!(common.join("reftable").is_dir());
        fs::write(
            common.join("branchy.cfg"),
            "[hook \"branchy\"]\n\tevent = pre-commit\n",
        )
        .unwrap();
        sh(
            &common,
            &["config", "includeIf.onbranch:other.path", "branchy.cfg"],
        );
        std::thread::sleep(Duration::from_millis(100));
        let shared = || common_command(&common);
        for _ in 0..2 {
            let (runs, git) = built(&shared);
            assert!(runs >= 1, "a reftable branch include was kept");
            assert!(hooks_off(&git).is_empty());
        }
        sh(&common, &["symbolic-ref", "HEAD", "refs/heads/other"]);
        assert_eq!(hooks_off(&built(&shared).1), ["branchy"]);
    }

    /// e-gitcache: a kept ref read never outlives a change to the ref,
    /// whoever makes it.
    #[test]
    fn a_kept_ref_read_follows_every_ref_change() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            fresh_reads();
            assert!(has_ref(&wt, "main"));
            let before = reads();
            assert!(has_ref(&wt, "main"));
            assert!(!has_ref(&wt, "topic"));
            assert!(!has_ref(&wt, "topic"));
            assert_eq!(reads(), before + 2, "main kept; a no asked again");
            // Made by another git: seen at once.
            sh(&wt, &["branch", "topic"]);
            assert!(has_ref(&wt, "topic"));
            // Packed, with no loose file left, then deleted.
            sh(&wt, &["pack-refs", "--all"]);
            assert!(has_ref(&wt, "topic"));
            sh(&wt, &["branch", "-D", "topic"]);
            assert!(!has_ref(&wt, "topic"));
            // Found again by another of git's rules.
            sh(&wt, &["tag", "topic"]);
            assert!(has_ref(&wt, "topic"));
            sh(&wt, &["update-ref", "-d", "refs/tags/topic"]);
            assert!(!has_ref(&wt, "topic"));
            // HEAD, followed through the branch it names.
            assert!(has_ref(&wt, "HEAD"));
            sh(&wt, &["checkout", "-q", "--orphan", "fresh"]);
            assert!(!has_ref(&wt, "HEAD"), "HEAD names an unborn branch");
            sh(&wt, &["commit", "-q", "--allow-empty", "-m", "second"]);
            assert!(has_ref(&wt, "HEAD"), "the branch HEAD names was born");
            // Another worktree's change to a shared ref.
            let primary = wt.parent().unwrap().join("repo");
            sh(&primary, &["branch", "shared"]);
            assert!(has_ref(&wt, "shared"));
        });
    }

    /// A ref's value read through [`cached_ref`] follows the ref: a commit
    /// on it, a reset, or a delete by another git is read at once, and an
    /// error is never kept.
    #[test]
    fn a_kept_ref_value_follows_the_ref() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            fresh_reads();
            let tip = |name: &str| {
                cached_ref(&wt, name, "test", || {
                    let out = command(&wt)
                        .args(["rev-parse", "--verify", "--quiet", name])
                        .run(None)
                        .map_err(|e| e.to_string())?;
                    if !out.status.success() {
                        return Err("missing".to_string());
                    }
                    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
                })
            };
            let first = tip("refs/heads/side").unwrap();
            let before = git_runs();
            assert_eq!(tip("refs/heads/side").unwrap(), first);
            assert_eq!(git_runs(), before, "kept");
            sh(&wt, &["commit", "-q", "--allow-empty", "-m", "next"]);
            let second = tip("refs/heads/side").unwrap();
            assert_ne!(second, first, "a commit is read at once");
            sh(&wt, &["update-ref", "refs/heads/side", &first]);
            assert_eq!(tip("refs/heads/side").unwrap(), first, "a reset too");
            // Packed: the loose file goes, the value stays.
            sh(&wt, &["pack-refs", "--all"]);
            assert_eq!(tip("refs/heads/side").unwrap(), first);
            assert!(tip("refs/heads/gone").is_err());
            // The hooks answer kept first (a new repository's config is
            // racy for a moment), so the count is the ref read's alone.
            settled(&|| command(&wt));
            let before = git_runs();
            assert!(tip("refs/heads/gone").is_err());
            assert_eq!(git_runs(), before + 1, "an error is read again");
            // Another purpose never shares the answer.
            let other = cached_ref(&wt, "refs/heads/side", "other", || {
                Ok::<_, String>("x".into())
            });
            assert_eq!(other.unwrap(), "x");
        });
    }

    /// A git that didn't answer (here: refused, as a timeout or a failed
    /// spawn would be) leaves nothing kept, so the next read asks again.
    #[test]
    fn a_read_git_didnt_answer_is_never_kept() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            fresh_reads();
            let checkout = checked_worktree(&wt).unwrap();
            let key = ValueKey::Ref {
                git_dir: checkout.git_dir.clone(),
                name: "main".into(),
                purpose: "has_ref",
            };
            let paths = ref_files(&checkout, "main");
            assert!(paths.is_some());
            let failed = cached_value(key.clone(), &checkout.common, paths.clone(), || {
                (None, false)
            });
            assert_eq!(failed, None);
            assert_eq!(kept_value(&key), None, "a failed read isn't kept");
            assert!(has_ref(&wt, "main"), "asked again, and found");
            // A key git reports unset is its answer, and kept.
            let common = checkout.common.clone();
            assert_eq!(read_common_config(&common, "mdkg.unset"), (None, true));
        });
    }

    /// A ref whose commit git can't read now (its object is away, as in an
    /// alternate that's unavailable) answers no, which is never kept: once
    /// the object is back, it's found.
    #[test]
    fn a_ref_whose_commit_is_unreadable_is_asked_again() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            fresh_reads();
            let common = common_dir(&wt).unwrap();
            let objects = common.join("objects");
            let away = common.join("objects-away");
            fs::rename(&objects, &away).unwrap();
            fs::create_dir(&objects).unwrap();
            assert!(!has_ref(&wt, "main"), "its commit can't be read");
            fs::remove_dir(&objects).unwrap();
            fs::rename(&away, &objects).unwrap();
            assert!(has_ref(&wt, "main"), "asked again, and found");
        });
    }

    /// Another worktree's refs (`main-worktree/HEAD`, `worktrees/<name>/HEAD`)
    /// resolve through files the cache doesn't stamp: never kept.
    #[test]
    fn another_worktrees_refs_are_never_kept() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            fresh_reads();
            let checkout = checked_worktree(&wt).unwrap();
            for name in ["main-worktree/HEAD", "worktrees/wt/HEAD"] {
                assert!(ref_files(&checkout, name).is_none(), "{name}");
            }
            assert!(has_ref(&wt, "main-worktree/HEAD"));
            let primary = wt.parent().unwrap().join("repo");
            sh(&primary, &["checkout", "-q", "--orphan", "unborn"]);
            assert!(!has_ref(&wt, "main-worktree/HEAD"), "seen at once");
        });
    }

    /// An object name, or anything but a plain ref name, is read every
    /// time: what names it isn't a file the cache can stamp.
    #[test]
    fn an_object_name_is_never_kept() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        sh(&wt, &["commit", "-q", "--allow-empty", "-m", "second"]);
        with_worktree_trust(&none(), || {
            let oid = rev_verify(&wt, "HEAD").unwrap().unwrap();
            for name in [oid.as_str(), &oid[..12], "HEAD~0", "main@{0}", "side^"] {
                let before = HAS_REF_READS.get();
                assert!(has_ref(&wt, name), "{name} did not resolve");
                assert!(has_ref(&wt, name), "{name} did not resolve again");
                assert_eq!(HAS_REF_READS.get() - before, 2, "{name} was kept");
            }
        });
    }

    /// A config value is kept while the config file is unchanged, includes
    /// or not.
    #[test]
    fn a_kept_config_read_follows_the_config_file() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            fresh_reads();
            let common = common_dir(&wt).unwrap();
            assert_eq!(common_config(&common, "mdkg.mainRef"), None);
            let before = git_runs();
            assert_eq!(common_config(&common, "mdkg.mainRef"), None);
            assert_eq!(git_runs(), before, "kept");
            sh(&wt, &["config", "mdkg.mainRef", "trunk"]);
            assert_eq!(
                common_config(&common, "mdkg.mainRef").as_deref(),
                Some("trunk")
            );
            sh(&wt, &["config", "mdkg.mainRef", "trunk2"]);
            assert_eq!(
                common_config(&common, "mdkg.mainRef").as_deref(),
                Some("trunk2")
            );
            // An include isn't followed, as `git config --file` doesn't
            // follow it: the value is read in-process and kept.
            let other = common.join("other.cfg");
            fs::write(&other, "[mdkg]\n\tmainRef = included\n").unwrap();
            sh(&wt, &["config", "include.path", other.to_str().unwrap()]);
            let before = git_runs();
            assert_eq!(
                common_config(&common, "mdkg.mainRef").as_deref(),
                Some("trunk2")
            );
            common_config(&common, "mdkg.mainRef");
            assert_eq!(git_runs(), before, "an include starts no git");
        });
    }

    #[test]
    fn distinct_config_keys_share_one_snapshot_parse() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            sh(&wt, &["config", "mdkg.mainRef", "trunk"]);
            sh(&wt, &["config", "mdkg.leaseScope", "checkout"]);
            fresh_reads();
            let common = common_dir(&wt).unwrap();
            assert_eq!(
                common_config(&common, "mdkg.mainRef").as_deref(),
                Some("trunk")
            );
            let before = git_runs();
            assert_eq!(
                common_config(&common, "mdkg.leaseScope").as_deref(),
                Some("checkout")
            );
            assert_eq!(common_config(&common, "mdkg.unset"), None);
            assert_eq!(
                git_runs(),
                before,
                "other keys reuse the same config listing"
            );
            sh(&wt, &["config", "mdkg.leaseScope", "new"]);
            assert_eq!(
                common_config(&common, "mdkg.leaseScope").as_deref(),
                Some("new")
            );
        });
    }

    #[test]
    fn own_config_value_preserves_unset_empty_and_invalid_values() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            let common = common_dir(&wt).unwrap();
            sh(&wt, &["config", "mdkg.graph.ref", ""]);
            assert_eq!(
                own_config_value(&common, "mdkg.graph.ref").unwrap(),
                Some(String::new())
            );
            assert_eq!(own_config_value(&common, "mdkg.unset").unwrap(), None);
            let mut bytes = fs::read(common.join("config")).unwrap();
            bytes.extend_from_slice(b"\n[mdkg \"graph\"]\nref = \xff\n");
            fs::write(common.join("config"), bytes).unwrap();
            assert!(own_config_value(&common, "mdkg.graph.ref").is_err());
        });
    }

    /// A key is matched as `git config --get` matches it: the section and
    /// name in any case, a subsection only as written.
    #[test]
    fn own_config_value_keeps_a_subsection_s_case() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            let common = common_dir(&wt).unwrap();
            sh(&wt, &["config", "mdkg.graph.A.ref", "x"]);
            for (key, value) in [
                ("mdkg.graph.A.ref", Some("x")),
                ("MDKG.graph.A.REF", Some("x")),
                ("mdkg.graph.a.ref", None),
            ] {
                let got = own_config_value(&common, key).unwrap();
                assert_eq!(got.as_deref(), value, "{key}");
                let out = Command::new("git")
                    .args(["config", "--file"])
                    .arg(common.join("config"))
                    .args(["--get", key])
                    .output()
                    .unwrap();
                assert_eq!(out.status.success(), value.is_some(), "git agrees on {key}");
            }
        });
    }

    /// mdkg's own writer, and the start of a turn or request, read every
    /// value again.
    #[test]
    fn a_write_check_and_fresh_reads_drop_kept_values() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            fresh_reads();
            let common = common_dir(&wt).unwrap();
            // Keys the write check itself doesn't read (it may keep those
            // again, under their stamps).
            assert!(has_ref(&wt, "main"));
            common_config(&common, "mdkg.unread");
            ready_to_write(&wt).unwrap();
            let before = reads();
            assert!(has_ref(&wt, "main"));
            common_config(&common, "mdkg.unread");
            assert_eq!(
                reads(),
                before + 1,
                "ref read again; unchanged config bytes reuse their parse"
            );
            fresh_reads();
            checked_worktree(&wt).unwrap();
            let before = reads();
            assert!(has_ref(&wt, "main"));
            // Its first git command reads the config's hooks too.
            assert!(reads() > before, "read again after fresh_reads");
        });
    }

    /// A config snapshot is parsed once per content: the same bytes reuse
    /// the listing, changed bytes are parsed again, and the ref-storage
    /// check reads a changed config at once.
    #[test]
    fn a_config_snapshot_is_parsed_once_per_content() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        fresh_reads();
        let one = b"[core]\n\tbare = false\n";
        let first = parse_config_snapshot(&wt, one).unwrap();
        let before = config::parses();
        assert_eq!(parse_config_snapshot(&wt, one).unwrap(), first);
        assert_eq!(config::parses(), before, "same bytes, kept");
        let two = b"[core]\n\tbare = true\n";
        assert_ne!(parse_config_snapshot(&wt, two).unwrap(), first);
        assert_eq!(config::parses(), before + 1);
        let common = common_dir(&wt).unwrap();
        require_files_ref_storage(&common).unwrap();
        let before = config::parses();
        require_files_ref_storage(&common).unwrap();
        assert_eq!(config::parses(), before, "unchanged config, kept");
        sh(&wt, &["config", "extensions.refStorage", "reftable"]);
        assert!(
            require_files_ref_storage(&common).is_err(),
            "changed: read again"
        );
    }

    #[test]
    fn a_read_reuses_the_check_and_a_fresh_check_sees_the_change() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        let first = checked_worktree_with_trust(&wt, &none()).unwrap();
        break_link(&wt);
        // Read paths keep what this process checked...
        assert_eq!(checked_worktree_with_trust(&wt, &none()).unwrap(), first);
        // ...a fresh check, as every write makes, doesn't...
        let refused = check_worktree_with_trust(&wt, &none()).unwrap_err();
        assert!(
            refused.to_string().contains("belongs to the worktree"),
            "{refused}"
        );
        // ...and its refusal drops the kept check, for reads too.
        assert!(checked_worktree_with_trust(&wt, &none()).is_err());
    }

    #[test]
    fn ready_to_write_checks_again_after_a_cached_read() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            ready_to_write(&wt).unwrap();
            checked_worktree(&wt).unwrap();
            break_link(&wt);
            assert!(checked_worktree(&wt).is_ok(), "the read is cached");
            let refused = ready_to_write(&wt).unwrap_err();
            assert!(
                refused.to_string().contains("belongs to the worktree"),
                "{refused}"
            );
        });
    }

    #[test]
    fn ready_to_write_with_ignorecase_checks_branch_and_collisions_in_two_spawns() {
        const PROBE: &str = "MDKG_READY_TO_WRITE_SPAWNS_TEST";
        if std::env::var_os(PROBE).is_some() {
            let (s, wt) = linked();
            let repo = s.0.join("repo");
            with_worktree_trust(&none(), || {
                // Happy path stays at 2 spawns (`symbolic-ref` + one `for-each-ref`)
                // whether `core.ignorecase` is false or true.
                for ignorecase in ["false", "true"] {
                    sh(&repo, &["config", "core.ignorecase", ignorecase]);
                    settled(&|| command(&wt));
                    let before = git_runs();
                    ready_to_write(&wt).unwrap();
                    let runs = git_runs() - before;
                    assert_eq!(
                        runs, 2,
                        "core.ignorecase={ignorecase} ran {runs} git commands"
                    );
                }
                // Detached HEAD moves no ref: preserved as `Ok(())` in a single
                // `symbolic-ref` spawn without touching `for-each-ref`.
                sh(&wt, &["checkout", "-q", "--detach"]);
                settled(&|| command(&wt));
                let before = git_runs();
                ready_to_write(&wt).unwrap();
                assert_eq!(git_runs() - before, 1);
            });
            return;
        }
        // Run in an isolated single-threaded child with `GIT_CONFIG_NOSYSTEM=1`
        // so concurrent `fresh_reads()` calls in sibling test threads cannot
        // invalidate the hooks cache mid-measurement and Git 2.41 does not
        // retry `git var GIT_CONFIG_SYSTEM`.
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "read_cache_tests::ready_to_write_with_ignorecase_checks_branch_and_collisions_in_two_spawns",
                "--test-threads=1",
            ])
            .env(PROBE, "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("test result: ok. 1 passed; 0 failed;"),
            "child did not execute exactly one test: {out:?}"
        );
    }

    #[test]
    fn ready_to_write_with_ignorecase_enforces_spelling_and_collision_guards() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, wt) = linked();
        let repo = s.0.join("repo");
        sh(&repo, &["config", "core.ignorecase", "true"]);
        // Pack `side` so the sibling-collision, descendant-conflict, and
        // case-mismatch checks work identically on case-sensitive and
        // case-insensitive disks.
        sh(&repo, &["pack-refs", "--all"]);
        with_worktree_trust(&none(), || {
            let common = common_dir(&wt).unwrap();
            let admin = check_fresh(&wt, &none()).unwrap().git_dir;
            let head_file = admin.join("HEAD");
            let saved_head = fs::read_to_string(&head_file).unwrap();
            let side_oid = rev_verify(&wt, "refs/heads/side").unwrap().unwrap();

            // Unborn branch is refused with the commit-first hint.
            fs::write(&head_file, "ref: refs/heads/unborn-branch\n").unwrap();
            let err = ready_to_write(&wt).unwrap_err().to_string();
            assert!(
                err.contains("isn't a branch spelled as git lists it")
                    && err.contains("needs a commit first, made with git"),
                "{err}"
            );

            // Case-mismatched HEAD is refused with the existing `--ignore-case` hint.
            fs::write(&head_file, "ref: refs/heads/Side\n").unwrap();
            let err = ready_to_write(&wt).unwrap_err().to_string();
            assert!(
                err.contains("isn't a branch spelled as git lists it")
                    && err.contains("(refs/heads/side; rename the branch to match)"),
                "{err}"
            );

            // Non-branch symbolic ref (tag) is refused.
            sh(&repo, &["tag", "v1", "main"]);
            fs::write(&head_file, "ref: refs/tags/v1\n").unwrap();
            let err = ready_to_write(&wt).unwrap_err().to_string();
            assert!(err.contains("which isn't a branch"), "{err}");

            // Packed `refs/heads/side` plus a loose descendant (`side/child` or
            // case-folded `SIDE/child`) is refused with the spelling error.
            fs::write(&head_file, &saved_head).unwrap();
            for dir_name in ["side", "SIDE"] {
                let conflict_dir = common.join("refs/heads").join(dir_name);
                fs::create_dir_all(&conflict_dir).unwrap();
                fs::write(conflict_dir.join("child"), format!("{side_oid}\n")).unwrap();
                let err = ready_to_write(&wt).unwrap_err().to_string();
                fs::remove_dir_all(&conflict_dir).unwrap();
                assert!(
                    err.contains("isn't a branch spelled as git lists it")
                        && !err.contains("needs a commit first"),
                    "{dir_name}: {err}"
                );
            }

            // Case-colliding sibling branch is refused.
            sh(&repo, &["branch", "SIDE", "main"]);
            let err = ready_to_write(&wt).unwrap_err().to_string();
            assert!(
                err.contains("collides with refs/heads/SIDE on this disk"),
                "{err}"
            );

            // Detached HEAD moves no ref: preserved as `Ok(())`.
            sh(&wt, &["checkout", "-q", "--detach"]);
            ready_to_write(&wt).unwrap();
        });
    }

    #[test]
    fn a_failed_check_of_a_subfolder_drops_its_worktree_too() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        let sub = wt.join("sub");
        fs::create_dir(&sub).unwrap();
        checked_worktree_with_trust(&wt, &none()).unwrap();
        break_link(&wt);
        assert!(check_worktree_with_trust(&sub, &none()).is_err());
        assert!(checked_worktree_with_trust(&wt, &none()).is_err());
    }

    fn head(dir: &Path) -> String {
        let out = command(dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .run(None)
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_bound_check_outlasts_another_threads_stale_publish() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, wt) = linked();
        let repo = s.0.join("repo");
        let at = wt.to_str().unwrap();
        // A thread checks the first worktree, then pauses before it
        // publishes; meanwhile that worktree moves away (keeping its admin
        // folder) and another branch is added at the same path.
        let stale = check_fresh(&wt, &none()).unwrap();
        sh(&repo, &["worktree", "move", at, "../moved"]);
        sh(&repo, &["worktree", "add", "-q", "-b", "other", at]);
        with_worktree_trust(&none(), || {
            let fresh = check_worktree(&wt).unwrap();
            assert_ne!(fresh.git_dir, stale.git_dir);
            let (checked, published) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    checked.wait();
                    // The paused thread publishes its older check last.
                    let mut list = CHECKOUTS.lock().unwrap();
                    list.retain(|(d, _, _)| *d != stale.top);
                    list.push((stale.top.clone(), none(), stale.clone()));
                    drop(list);
                    published.wait();
                });
                with_checkout(&fresh, || {
                    checked.wait();
                    published.wait();
                    assert_eq!(head(&wt), "other", "the bound check is used");
                });
            });
            // Unbound, the read takes what the cache holds: the race.
            assert_eq!(head(&wt), "side");
        });
        fresh_reads();
    }

    #[test]
    fn a_fresh_check_inside_a_binding_replaces_or_ends_it() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, wt) = linked();
        let repo = s.0.join("repo");
        let at = wt.to_str().unwrap();
        with_worktree_trust(&none(), || {
            let bound = check_worktree(&wt).unwrap();
            with_checkout(&bound, || {
                // The worktree is replaced under the binding; a write's
                // fresh check sees it, and the commands after it do too.
                sh(&repo, &["worktree", "move", at, "../moved"]);
                sh(&repo, &["worktree", "add", "-q", "-b", "other", at]);
                assert_eq!(head(&wt), "side", "still bound");
                ready_to_write(&wt).unwrap();
                assert_eq!(head(&wt), "other", "the fresh check replaced it");
                // A fresh check that fails ends the binding: commands check
                // again, and are refused.
                break_link(&wt);
                assert!(check_worktree(&wt).is_err());
                assert!(checkout_for(&wt).is_err(), "a failed check left it bound");
            });
        });
        fresh_reads();
    }

    #[test]
    fn a_bound_top_that_is_gone_keeps_the_bound_check() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, wt) = linked();
        with_worktree_trust(&none(), || {
            let bound = check_worktree(&wt).unwrap();
            with_checkout(&bound, || {
                fs::rename(&wt, s.0.join("moved")).unwrap();
                // Reads that need only the check still get the bound one.
                assert_eq!(checkout_for(&wt).unwrap(), bound);
                assert_eq!(common_dir(&wt).unwrap(), bound.common);
                // A git command has no folder to run in.
                let out = command(&wt).args(["rev-parse", "HEAD"]).run(None).unwrap();
                assert!(!out.status.success());
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains(&*wt.to_string_lossy()),
                    "{out:?}"
                );
                fs::rename(s.0.join("moved"), &wt).unwrap();
            });
        });
        fresh_reads();
    }

    #[test]
    fn a_bound_top_swapped_for_a_link_is_refused() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, wt) = linked();
        let repo = s.0.join("repo");
        let other = s.0.join("other");
        sh(&repo, &["worktree", "add", "-q", "-b", "other", "../other"]);
        let unpinned = none();
        let pinned = WorktreeTrust {
            common: Some(repo.join(".git")),
            worktree: Some(wt.clone()),
        };
        for trust in [unpinned, pinned] {
            with_worktree_trust(&trust, || {
                let bound = check_worktree(&wt).unwrap();
                let (checked, swapped) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        checked.wait();
                        // Another process moves the worktree away and
                        // leaves a link to a second one in its place.
                        fs::rename(&wt, s.0.join("moved")).unwrap();
                        std::os::unix::fs::symlink(&other, &wt).unwrap();
                        swapped.wait();
                    });
                    with_checkout(&bound, || {
                        checked.wait();
                        swapped.wait();
                        let refused = command(&wt)
                            .args(["rev-parse", "HEAD"])
                            .run(None)
                            .unwrap_err();
                        assert!(
                            refused.to_string().contains("not the worktree checked"),
                            "{refused}"
                        );
                    });
                });
                fs::remove_file(&wt).unwrap();
                fs::rename(s.0.join("moved"), &wt).unwrap();
            });
            fresh_reads();
        }
    }

    #[test]
    fn a_bound_folder_that_joins_an_outer_worktree_ends_its_binding() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, _wt) = linked();
        let repo = s.0.join("repo");
        let inner = repo.join("inner");
        fs::create_dir(&inner).unwrap();
        crate::test_git::init(&inner, "main");
        sh(&inner, &["commit", "-q", "--allow-empty", "-m", "inner"]);
        with_worktree_trust(&none(), || {
            let bound = check_worktree(&inner).unwrap();
            assert_eq!(bound.top, inner);
            with_checkout(&bound, || {
                // Its own repository goes: git now places the folder in
                // the outer worktree, and a fresh check says so.
                fs::remove_dir_all(inner.join(".git")).unwrap();
                assert_eq!(check_worktree(&inner).unwrap().top, repo);
                assert_eq!(checkout_for(&inner).unwrap().top, repo, "still bound");
            });
        });
        fresh_reads();
    }

    #[test]
    fn a_check_below_a_bound_folder_that_joined_an_outer_worktree_ends_it() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, _wt) = linked();
        let repo = s.0.join("repo");
        let inner = repo.join("inner");
        fs::create_dir_all(inner.join("sub")).unwrap();
        crate::test_git::init(&inner, "main");
        sh(&inner, &["commit", "-q", "--allow-empty", "-m", "inner"]);
        let nested = inner.join("nested");
        fs::create_dir(&nested).unwrap();
        crate::test_git::init(&nested, "main");
        sh(&nested, &["commit", "-q", "--allow-empty", "-m", "nested"]);
        with_worktree_trust(&none(), || {
            let bound = check_worktree(&inner).unwrap();
            with_checkout(&bound, || {
                // A repository nested inside the bound one leaves it bound.
                assert_eq!(check_worktree(&nested).unwrap().top, nested);
                // The bound folder's own repository goes. While still
                // bound, a read there gets the bound check, not a fresh
                // one, which would now find the outer worktree.
                fs::remove_dir_all(inner.join(".git")).unwrap();
                assert_eq!(checkout_for(&inner).unwrap(), bound, "unbound");
                // A check of a folder below it finds the outer worktree.
                assert_eq!(check_worktree(&inner.join("sub")).unwrap().top, repo);
                assert_eq!(checkout_for(&inner).unwrap().top, repo, "still bound");
            });
        });
        fresh_reads();
    }

    #[test]
    fn an_ended_binding_checks_fresh_not_the_shared_cache() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        with_worktree_trust(&none(), || {
            let bound = check_worktree(&wt).unwrap();
            with_checkout(&bound, || {
                break_link(&wt);
                assert!(check_worktree(&wt).is_err());
                // Another thread publishes the check it made before the
                // break.
                let mut list = CHECKOUTS.lock().unwrap();
                list.push((wt.clone(), none(), bound.clone()));
                drop(list);
                assert!(checkout_for(&wt).is_err(), "the stale publish was read");
            });
        });
        fresh_reads();
    }

    #[test]
    fn a_binding_covers_only_its_top_and_its_scope() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, wt) = linked();
        let repo = s.0.join("repo");
        with_worktree_trust(&none(), || {
            let bound = check_worktree(&wt).unwrap();
            with_checkout(&bound, || {
                // Another folder still checks for itself.
                assert_eq!(head(&repo), "main");
                // Another trust context doesn't see the binding.
                let elsewhere = WorktreeTrust {
                    common: Some(s.0.clone()),
                    worktree: None,
                };
                with_worktree_trust(&elsewhere, || {
                    assert!(checkout_for(&wt).is_err());
                });
                assert_eq!(head(&wt), "side");
            });
            assert!(BOUND.with(|b| b.borrow().is_empty()), "unbound on exit");
        });
        fresh_reads();
    }

    #[test]
    fn fresh_reads_forgets_every_kept_check() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (_s, wt) = linked();
        checked_worktree_with_trust(&wt, &none()).unwrap();
        break_link(&wt);
        assert!(checked_worktree_with_trust(&wt, &none()).is_ok());
        fresh_reads();
        assert!(checked_worktree_with_trust(&wt, &none()).is_err());
    }

    #[test]
    fn a_kept_check_serves_only_its_own_trust_context() {
        let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (s, wt) = linked();
        checked_worktree_with_trust(&wt, &none()).unwrap();
        let elsewhere = WorktreeTrust {
            common: Some(s.0.clone()),
            worktree: None,
        };
        let refused = checked_worktree_with_trust(&wt, &elsewhere).unwrap_err();
        assert!(
            refused.to_string().contains("isn't the trusted one"),
            "{refused}"
        );
        let pinned = WorktreeTrust {
            common: Some(s.0.join("repo/.git")),
            worktree: Some(wt.clone()),
        };
        assert!(checked_worktree_with_trust(&wt, &pinned).unwrap().pinned);
        assert!(!checked_worktree_with_trust(&wt, &none()).unwrap().pinned);
    }
}

#[cfg(test)]
mod object_reader_tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn git_out(dir: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out.stdout
    }

    /// A repository in `format` with a file, a folder and a commit.
    fn repo(format: &str) -> Scratch {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mdkg-objects-{}-{id}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        git_out(
            &dir,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ],
        );
        fs::write(dir.join("a.md"), "alpha\n").unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/b.md"), "beta\n").unwrap();
        git_out(&dir, &["add", "."]);
        git_out(&dir, &["commit", "-q", "-m", "first"]);
        Scratch(dir)
    }

    fn trusted<T>(f: impl FnOnce() -> T) -> T {
        with_worktree_trust(&WorktreeTrust::default(), f)
    }

    #[test]
    fn reads_objects_and_trees_in_either_object_format() {
        for format in ["sha1", "sha256"] {
            let s = repo(format);
            trusted(|| {
                let mut reader = ObjectReader::open(&s.0).unwrap();
                let head = String::from_utf8(git_out(&s.0, &["rev-parse", "HEAD"])).unwrap();
                let info = reader.info("HEAD").unwrap().unwrap();
                assert_eq!(
                    (info.oid.as_str(), info.kind.as_str()),
                    (head.trim(), "commit")
                );
                let (blob, data) = reader.contents("HEAD:a.md", 1024).unwrap().unwrap();
                assert_eq!(
                    (blob.kind.as_str(), data.as_slice()),
                    ("blob", b"alpha\n".as_slice())
                );
                let (info, tree) = reader.tree("HEAD^{tree}", 4096).unwrap().unwrap();
                assert_eq!(info.kind, "tree");
                let listed = String::from_utf8(git_out(&s.0, &["ls-tree", "HEAD"])).unwrap();
                let expected: Vec<(String, String, String)> = listed
                    .lines()
                    .map(|l| {
                        let (meta, name) = l.split_once('\t').unwrap();
                        let mut f = meta.split(' ');
                        let mode = f.next().unwrap().trim_start_matches('0').to_string();
                        f.next();
                        (mode, name.to_string(), f.next().unwrap().to_string())
                    })
                    .collect();
                let got: Vec<(String, String, String)> = tree
                    .iter()
                    .map(|e| {
                        (
                            e.mode.clone(),
                            String::from_utf8(e.name.clone()).unwrap(),
                            e.oid.clone(),
                        )
                    })
                    .collect();
                assert_eq!(got, expected, "{format}");
                // A missing object leaves the reader usable.
                assert_eq!(reader.info("HEAD:nothing.md").unwrap(), None);
                assert_eq!(
                    reader.contents("HEAD:sub/b.md", 64).unwrap().unwrap().1,
                    b"beta\n"
                );
            });
        }
    }

    #[test]
    fn a_bad_name_is_refused_without_stopping_the_reader() {
        let s = repo("sha1");
        trusted(|| {
            let mut reader = ObjectReader::open(&s.0).unwrap();
            for name in ["", "HEAD\ninfo HEAD", "HEAD\0"] {
                let refused = reader.info(name).unwrap_err();
                assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{name:?}");
            }
            assert!(reader.info("HEAD").unwrap().is_some());
        });
    }

    #[test]
    fn an_object_over_the_cap_stops_git_s_reader_and_a_wrong_kind_doesnt() {
        // Read through `cat-file` (as a reftable repository is), whose
        // stream can't stay in step past an object it refused.
        let s = repo("sha256");
        let through_git = || ObjectReader {
            backend: Backend::Process(CatFile::open(&s.0).unwrap()),
        };
        trusted(|| {
            let mut reader = through_git();
            assert!(reader.contents("HEAD:a.md", 3).is_err());
            let stopped = reader.info("HEAD").unwrap_err();
            assert!(
                stopped.to_string().contains("stopped after an error"),
                "a stopped reader answers nothing: {stopped}"
            );
            // A blob read whole where a tree was wanted leaves the stream
            // in step, so the reader goes on.
            let mut reader = through_git();
            let refused = reader.tree("HEAD:a.md", 1024).unwrap_err();
            assert!(refused.to_string().contains("not a tree"), "{refused}");
            assert!(reader.info("HEAD").unwrap().is_some());
        });
    }

    #[test]
    fn an_object_over_the_cap_is_refused_in_process_and_the_reader_goes_on() {
        let s = repo("sha1");
        trusted(|| {
            let mut reader = ObjectReader::open(&s.0).unwrap();
            let refused = reader.contents("HEAD:a.md", 3).unwrap_err();
            assert!(
                refused.to_string().contains("over the 3 allowed"),
                "{refused}"
            );
            let refused = reader.tree("HEAD:a.md", 1024).unwrap_err();
            assert!(refused.to_string().contains("not a tree"), "{refused}");
            assert!(reader.info("HEAD").unwrap().is_some());
        });
    }

    #[test]
    fn deltas_in_a_pack_read_the_same_with_any_delta_base_cache() {
        let shared: String = (0..400)
            .map(|n| format!("line {n} of a body every version shares\n"))
            .collect();
        for (limit, bytes) in [
            (None, 4 << 20),
            (Some("0"), 0),
            (Some("1"), 1),
            (Some("64k"), 64 << 10),
        ] {
            let s = repo("sha1");
            if let Some(limit) = limit {
                git_out(&s.0, &["config", "core.deltaBaseCacheLimit", limit]);
            }
            // Thirty files a line apart, packed so that most are deltas.
            let mut versions = Vec::new();
            for i in 0..30 {
                let text =
                    shared.replace(&format!("line {i} of"), &format!("line {i}, changed, of"));
                fs::write(s.0.join(format!("v{i}.md")), &text).unwrap();
                versions.push(text);
            }
            git_out(&s.0, &["add", "."]);
            git_out(&s.0, &["commit", "-q", "-m", "versions"]);
            git_out(&s.0, &["repack", "-a", "-d", "-f", "-q"]);
            let packs = fs::read_dir(s.0.join(".git/objects/pack")).unwrap();
            let index = packs
                .map(|e| e.unwrap().path())
                .find(|p| p.extension().is_some_and(|x| x == "idx"))
                .unwrap();
            let listed = git_out(&s.0, &["verify-pack", "-v", index.to_str().unwrap()]);
            assert!(
                String::from_utf8_lossy(&listed).contains("chain length = "),
                "the fixture packs no delta"
            );
            let repo = objects::open_repo(&s.0.join(".git")).unwrap();
            assert_eq!(objects::delta_base_cache_bytes(&repo), bytes, "{limit:?}");
            trusted(|| {
                checked_worktree(&s.0).unwrap();
                let mut reader = ObjectReader::open(&s.0).unwrap();
                assert!(matches!(reader.backend, Backend::InProcess(_)));
                // Twice, so the second pass reads bases the cache kept.
                for _ in 0..2 {
                    for (i, text) in versions.iter().enumerate() {
                        let (_, body) = reader
                            .contents(&format!("HEAD:v{i}.md"), 1 << 20)
                            .unwrap()
                            .unwrap();
                        assert_eq!(body, text.as_bytes(), "{limit:?} v{i}");
                    }
                }
            });
        }
    }

    #[test]
    fn objects_are_read_without_starting_git_in_either_object_format() {
        for format in ["sha1", "sha256"] {
            read_without_starting_git(format);
        }
    }

    fn read_without_starting_git(format: &str) {
        let s = repo(format);
        trusted(|| {
            // The worktree check is the caller's, once per process.
            checked_worktree(&s.0).unwrap();
            let before = (children::spawned_here(), git_runs());
            let mut reader = ObjectReader::open(&s.0).unwrap();
            assert!(matches!(reader.backend, Backend::InProcess(_)));
            assert!(reader.info("HEAD").unwrap().is_some());
            assert!(reader.contents("HEAD:sub/b.md", 64).unwrap().is_some());
            assert!(reader.tree("HEAD^{tree}", 4096).unwrap().is_some());
            let full = reader.info("HEAD:a.md").unwrap().unwrap().oid;
            assert_eq!(reader.contents(&full, 64).unwrap().unwrap().1, b"alpha\n");
            assert_eq!(reader.info(&"0".repeat(full.len())).unwrap(), None);
            assert_eq!((children::spawned_here(), git_runs()), before);
        });
    }

    #[test]
    fn a_git_that_doesnt_answer_is_killed_at_the_limit() {
        let mut silent = Command::new("/bin/sh");
        silent.args(["-c", "cat > /dev/null"]).process_group(0);
        let mut reader = CatFile::spawned(silent, 20, Duration::from_millis(200)).unwrap();
        let pid = reader.child().id();
        let started = Instant::now();
        let error = reader.info("HEAD").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            reader.child().child().try_wait().unwrap().is_some(),
            "{pid} still runs"
        );
        let refused = reader.info("HEAD").unwrap_err();
        assert!(
            refused.to_string().contains("stopped after an error"),
            "{refused}"
        );
    }

    #[test]
    fn an_answer_out_of_step_stops_the_reader() {
        // Each script answers its first request with a malformed frame.
        let oid = "a".repeat(40);
        // Whole frames must fail on parsing; only the truncated body
        // waits for the time limit.
        for (answer, truncated) in [
            (format!("{oid} blob x\\n"), false),
            (format!("{oid} blob\\n"), false),
            (format!("{oid} blob 3\\nab"), true),
            (format!("{oid} blob 3\\nabcX"), false),
            ("garbage\\n".to_string(), false),
        ] {
            // A generous limit for whole frames, so a slow machine can't
            // turn a parse failure into a timeout.
            let limit = Duration::from_millis(if truncated { 300 } else { 10_000 });
            let mut fake = Command::new("/bin/sh");
            fake.args([
                "-c",
                &format!("read line; printf '{answer}'; cat > /dev/null"),
            ])
            .process_group(0);
            let mut reader = CatFile::spawned(fake, 20, limit).unwrap();
            let failed = reader.contents("HEAD", 64).unwrap_err();
            assert_eq!(
                failed.kind() == io::ErrorKind::TimedOut,
                truncated,
                "{answer}: {failed}"
            );
            // Refused by the stopped reader itself, not by a second wait.
            let refused = reader.info("HEAD").unwrap_err();
            assert!(
                refused.to_string().contains("stopped after an error"),
                "{answer}: {refused}"
            );
        }
    }

    #[test]
    fn dropping_the_reader_ends_its_git() {
        // Read through `cat-file`, as a reftable repository is.
        let s = repo("sha256");
        let mut reader = trusted(|| ObjectReader {
            backend: Backend::Process(CatFile::open(&s.0).unwrap()),
        });
        assert!(reader.info("HEAD").unwrap().is_some());
        let Backend::Process(cat) = &reader.backend else {
            unreachable!();
        };
        let pid = cat.child().id();
        drop(reader);
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "cat-file {pid} outlived its reader");
    }

    #[test]
    fn a_tree_that_cant_be_read_is_an_error() {
        for data in [
            b"100644 a".as_slice(),
            b"100644 a\0short",
            b" a\0aaaaaaaaaaaaaaaaaaaa",
            b"10x644 a\0aaaaaaaaaaaaaaaaaaaa",
            b"100644 \0aaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(parse_tree(data, 20).is_err(), "{data:?}");
        }
        let entries = parse_tree(b"40000 d\0aaaaaaaaaaaaaaaaaaaa", 20).unwrap();
        assert_eq!(entries[0].mode, "40000");
        assert_eq!(entries[0].oid, "61".repeat(20));
    }
}

#[cfg(test)]
#[path = "../tests/support/git.rs"]
mod test_git;
