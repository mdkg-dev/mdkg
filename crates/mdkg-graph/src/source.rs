//! Sources: resolving a source name and a path to the exact bytes it
//! names, and the source cache that keeps them.
//!
//! - **The lock.** `.mdkg/sources.json` at the graph root
//!   ([`mdkg_format::source_lock`]) pins each source name to one full
//!   commit. `.` names this repository and takes no row.
//! - **Resolution** never starts a process or touches the network. `.`
//!   reads the worktree's files as they are, as node files are read, so an
//!   edit drifts before it's committed: no link is followed (one is read as
//!   a link, as git keeps it), and `.git` entries are skipped. A
//!   `git+file://` source is a lock lookup, then one tree lookup at its
//!   locked commit, in-process through gix ([`mdkg_git::source`]). A
//!   remote source (`git+https://`, `git+ssh://`) is read from the cache
//!   repository a `source fetch` filled.
//! - **The digest** is the target's sha256 tree manifest
//!   ([`mdkg_format::source_digest`]), the same for a SHA-1 or SHA-256
//!   repository.
//! - **The cache** is `<git common dir>/mdkg/sources/`, beside the graph
//!   cache and shared by every worktree. It's derived: everything in it
//!   can be read again from its source. A locked source's target, once
//!   read, is kept there by content (`blobs/<sha256>`) with a record of
//!   its files (`targets/<key>.json`). The source repository is always
//!   read when it's there, so nothing in the cache can stand in for the
//!   locked commit; the cache answers only when the repository is gone.
//!   An explicit fetch (`source fetch` or `update`)
//!   keeps a source's commits in a bare repository of the cache,
//!   `repos/<key>.git` (one per URL, [`Sources::repo_dir`]), through the
//!   hardened runner's source fetch ([`mdkg_git::Git::source_fetch`]) over
//!   the transports `sources.protocols` allows. It fetches into a staging
//!   repository beside it and switches by writing the commit's manifest
//!   last, so an interrupted fetch keeps the old snapshot
//!   ([`crate::source_snapshot`]). Reads from it are in-process, by the
//!   locked commit's id, of a commit with a manifest only, and come
//!   before the target records.
//!   It follows the graph cache's rules: paths confined (`mdkg` and
//!   `mdkg/sources` must be real folders, no link is followed, every file
//!   is opened with `O_NOFOLLOW`), files read-only (0444), and every read
//!   bounded by the `sources.limits` settings ([`Limits`]). A cached file
//!   is checked against its sha256 and the record against its digest;
//!   anything that doesn't match is a miss.

use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use mdkg_format::hash::Digest;
use mdkg_format::program::BIN;
use mdkg_format::source_anchor;
use mdkg_format::source_digest::{self, Entry, Mode};
use mdkg_format::source_lock::{self, Entry as Row, Lock};
use mdkg_format::{Code, Diagnostic};
use mdkg_git::source::{Bounds, Found, SourceFile, SourceRepo, Transports};
use serde_json::{Value, json};

use crate::GraphError;
use crate::cache::{self, Placed};
use crate::source_snapshot::{self as snapshot, Stage};

/// The source cache, relative to the git common dir.
pub const CACHE_DIR: &str = "mdkg/sources";
/// The largest target record the cache reads.
const MAX_RECORD_BYTES: u64 = 16 << 20;

/// What one source read may take: the `sources.limits` settings. A target
/// over any of them is refused whole, never truncated
/// (`source.too_large`). With them, what a fetch may do: the cache's size
/// and the transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `sources.limits.max_file_bytes`: one file (default 8 MiB).
    pub max_file_bytes: u64,
    /// `sources.limits.max_target_bytes`: all of a target's files
    /// (default 64 MiB).
    pub max_target_bytes: u64,
    /// `sources.limits.max_files`: a folder target's files (default
    /// 10,000).
    pub max_files: u64,
    /// `sources.limits.max_history`: the commits `source diff` walks back
    /// through this checkout's history for the bytes a node recorded
    /// (default 10,000).
    pub max_history: u64,
    /// `sources.limits.max_cache_bytes`: the whole source cache, checked
    /// after each fetch, before it's kept (default 1 GiB).
    pub max_cache_bytes: u64,
    /// `sources.protocols`: the transports a fetch may use, of `https`,
    /// `ssh` and `file` (default all three).
    pub protocols: Transports,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 8 << 20,
            max_target_bytes: 64 << 20,
            max_files: 10_000,
            max_history: 10_000,
            max_cache_bytes: 1 << 30,
            protocols: Transports::ALL,
        }
    }
}

impl Limits {
    /// The limits a config sets, each a positive integer, else its
    /// default. `sources.protocols`, when it's there and not null, allows
    /// only the names it lists; anything but a list allows none.
    pub fn from_config(config: &Value) -> Self {
        let at = |key: &str| {
            config
                .pointer(&format!("/sources/limits/{key}"))
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
        };
        let d = Self::default();
        Self {
            max_file_bytes: at("max_file_bytes").unwrap_or(d.max_file_bytes),
            max_target_bytes: at("max_target_bytes").unwrap_or(d.max_target_bytes),
            max_files: at("max_files").unwrap_or(d.max_files),
            max_history: at("max_history").unwrap_or(d.max_history),
            max_cache_bytes: at("max_cache_bytes").unwrap_or(d.max_cache_bytes),
            protocols: match config.pointer("/sources/protocols") {
                None | Some(Value::Null) => d.protocols,
                Some(Value::Array(names)) => {
                    Transports::of_names(names.iter().filter_map(Value::as_str))
                }
                Some(_) => Transports::of_names([]),
            },
        }
    }

    fn bounds(&self) -> Bounds {
        Bounds {
            max_file_bytes: self.max_file_bytes,
            max_total_bytes: self.max_target_bytes,
            max_files: self.max_files,
        }
    }
}

/// One file of a resolved target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// Relative to the target, parts joined by `/`; empty when the target
    /// is this one file.
    pub path: Vec<u8>,
    pub mode: Mode,
    pub bytes: Vec<u8>,
}

/// A resolved target: its files, and their digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The commit read: the lock's; `None` for `.`, read from the
    /// worktree's files.
    pub commit: Option<String>,
    /// Sorted by path.
    pub files: Vec<File>,
    /// The tree-manifest digest.
    pub digest: Digest,
    /// Whether the bytes came from the source cache.
    pub cached: bool,
}

/// What resolving a source name and path found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Found(Target),
    /// The lock has no such source.
    Unknown,
    /// The source's repository isn't where the lock says, and the cache
    /// doesn't hold the target.
    NotCached,
    /// The source's repository has no such commit.
    NoCommit,
    /// The commit (for `.`, the worktree) has nothing at the path.
    NoPath,
}

/// This checkout's `HEAD`, as [`Sources::head`] opened it.
#[derive(Debug)]
pub struct Head {
    repo: SourceRepo,
    commit: Option<String>,
}

impl Head {
    /// `HEAD`'s commit; `None` on a branch with no commit yet.
    pub fn commit(&self) -> Option<&str> {
        self.commit.as_deref()
    }
}

/// The lock at the graph root `root`: empty when there's no file.
pub fn read_lock(root: &Path) -> Result<Lock, GraphError> {
    let path = root.join(source_lock::PATH);
    let bytes = match cache::read_regular(&path, source_lock::MAX_BYTES) {
        Ok(Some((bytes, _))) => bytes,
        Ok(None) => return Ok(Lock::default()),
        Err(e) => {
            return Err(GraphError::failure(
                Code::IoReadFailed,
                format!("can't read {}: {e}", source_lock::PATH),
            )
            .at(source_lock::PATH, None));
        }
    };
    parse_lock(&bytes)
}

/// The lock in `bytes`, as [`read_lock`] parses a file's: for a graph
/// read at a commit, whose lock its caller reads from git's objects within
/// [`source_lock::MAX_BYTES`].
pub fn parse_lock(bytes: &[u8]) -> Result<Lock, GraphError> {
    Lock::parse(bytes).map_err(|e| {
        GraphError::failure(Code::ConfigInvalid, e.to_string()).at(source_lock::PATH, None)
    })
}

/// A graph's sources, ready to resolve: its lock, read once, and the
/// checkout whose repository `.` names and whose common dir holds the
/// cache.
#[derive(Debug)]
pub struct Sources {
    /// The checkout's top folder, canonical: where `.` is read.
    top: PathBuf,
    lock: Lock,
    limits: Limits,
    /// The git common dir, canonical.
    common: PathBuf,
    cache: PathBuf,
    /// Whether resolving a target from a present local source persists it
    /// into `<common>/mdkg/sources`. Disabled during non-writing diagnostics
    /// and validation reports.
    persist_cache: bool,
}

impl Sources {
    /// The sources of the graph at `root`, read from the worktree `top`
    /// (in ref mode the graph root is the graph cache, and `top` is the
    /// checkout).
    pub fn open(root: &Path, top: &Path, limits: Limits) -> Result<Self, GraphError> {
        let lock = read_lock(root)?;
        Self::with_lock(lock, top, limits)
    }

    /// [`Sources::open`] with the lock already read.
    pub fn with_lock(lock: Lock, top: &Path, limits: Limits) -> Result<Self, GraphError> {
        let this = SourceRepo::of_checkout(top).map_err(|e| read_failed("this repository", e))?;
        let common = this.common_dir().to_path_buf();
        let top = this
            .top()
            .ok_or_else(|| GraphError::failure(Code::IoReadFailed, "this checkout has no top"))?
            .to_path_buf();
        Ok(Self {
            top,
            lock,
            limits,
            cache: common.join(CACHE_DIR),
            common,
            persist_cache: true,
        })
    }

    /// Disables persisting resolved targets into `<common>/mdkg/sources`,
    /// keeping reads and checks free of cache writes.
    pub fn without_cache_writes(mut self) -> Self {
        self.persist_cache = false;
        self
    }

    pub fn lock(&self) -> &Lock {
        &self.lock
    }

    /// The cache folder: `<git common dir>/mdkg/sources`.
    pub fn cache_dir(&self) -> &Path {
        &self.cache
    }

    /// The checkout's top folder, canonical: where `.` is read.
    pub fn top(&self) -> &Path {
        &self.top
    }

    /// `.`'s target at `path` as a commit on this checkout's first-parent
    /// history holds it with the digest `recorded`: the newest such
    /// version within `sources.limits.max_history` commits of `HEAD`, read
    /// in-process and never cached. `None` when no version there has it.
    pub fn recorded_version(
        &self,
        path: &str,
        recorded: &Digest,
    ) -> Result<Option<Target>, GraphError> {
        let this =
            SourceRepo::of_checkout(&self.top).map_err(|e| read_failed("this repository", e))?;
        let versions = this
            .versions(path, self.limits.max_history)
            .map_err(|e| read_failed("this repository's history", e))?;
        for commit in versions {
            // A version over the limits is no answer; an older one may be.
            if let Ok(Resolution::Found(target)) = self.read_from(&this, &commit, path)
                && target.digest == *recorded
            {
                return Ok(Some(target));
            }
        }
        Ok(None)
    }

    /// This checkout's `HEAD`, opened once to read `.`'s targets there
    /// ([`Sources::at_head`]). Read in-process; nothing is written.
    pub fn head(&self) -> Result<Head, GraphError> {
        let repo =
            SourceRepo::of_checkout(&self.top).map_err(|e| read_failed("this repository", e))?;
        let commit = repo
            .head_commit()
            .map_err(|e| read_failed("this repository's HEAD", e))?;
        Ok(Head { repo, commit })
    }

    /// The digest of `.`'s target at `path` as `head`'s commit holds it:
    /// `None` when that commit has nothing there, or there's no commit
    /// yet. A target over `sources.limits` is `source.too_large`. Never
    /// cached, and nothing in the worktree or its index is written.
    pub fn at_head(&self, head: &Head, path: &str) -> Result<Option<Digest>, GraphError> {
        let Some(commit) = &head.commit else {
            return Ok(None);
        };
        Ok(match self.read_from(&head.repo, commit, path)? {
            Resolution::Found(target) => Some(target.digest),
            _ => None,
        })
    }

    /// The bytes `path` names in source `name`, and their digest. A
    /// target read from its repository is kept in the cache, and a cache
    /// that can't keep it is an error here.
    pub fn resolve(&self, name: &str, path: &str) -> Result<Resolution, GraphError> {
        let (found, kept) = self.read_target(name, path)?;
        kept.map_err(|e| GraphError::failure(Code::IoWriteFailed, e.to_string()))?;
        Ok(found)
    }

    /// [`Sources::resolve`], with keeping the target in the cache reported
    /// apart: bytes already read are checked even when the cache can't be
    /// written (a read-only checkout).
    pub(crate) fn read_target(
        &self,
        name: &str,
        path: &str,
    ) -> Result<(Resolution, cache::Result<()>), GraphError> {
        if name == source_lock::THIS {
            return Ok((self.read_worktree(path)?, Ok(())));
        }
        let Some(entry) = self.lock.get(name) else {
            return Ok((Resolution::Unknown, Ok(())));
        };
        let key = target_key(&entry.commit, path);
        // The repository, when it's there, is the only authority for its
        // commit: the cache answers only when it's gone.
        let present = entry
            .file_path()
            .map(Path::new)
            .filter(|dir| std::fs::symlink_metadata(dir).is_ok());
        let Some(dir) = present else {
            self.cache_root()
                .map_err(|e| read_failed("the source cache", e))?;
            if let Some(repo) = self.fetched_repo(entry)? {
                let found = match self.read_from(&repo, &entry.commit, path)? {
                    Resolution::Found(target) => Resolution::Found(Target {
                        cached: true,
                        ..target
                    }),
                    other => other,
                };
                return Ok((found, Ok(())));
            }
            let found = match self.cached(&key, &entry.commit, name, path)? {
                Some(target) => Resolution::Found(target),
                None => Resolution::NotCached,
            };
            return Ok((found, Ok(())));
        };
        let repo = SourceRepo::open(dir).map_err(|e| read_failed(&format!("source {name}"), e))?;
        let found = self.read_from(&repo, &entry.commit, path)?;
        let kept = match &found {
            Resolution::Found(target) if self.persist_cache => self.keep(&key, path, target),
            _ => Ok(()),
        };
        Ok((found, kept))
    }

    /// The bare repository of the cache that keeps the commits fetched
    /// from `url`: `<cache>/repos/<key>.git`, its key the sha256 of the
    /// URL, so two names of one URL share it.
    pub fn repo_dir(&self, url: &str) -> PathBuf {
        self.cache
            .join("repos")
            .join(format!("{}.git", url_key(url)))
    }

    /// Whether `entry`'s locked commit was fetched into its cache
    /// repository (its manifest is there), so it reads here with no
    /// network.
    pub fn fetched(&self, entry: &Row) -> bool {
        matches!(self.fetched_repo(entry), Ok(Some(_)))
    }

    /// The cache repository holding `entry`'s locked commit, opened
    /// in-process; `None` when there's none, or the commit has no
    /// manifest (no fetch of it finished), or it isn't there.
    fn fetched_repo(&self, entry: &Row) -> Result<Option<SourceRepo>, GraphError> {
        if !snapshot::has(&self.cache, &url_key(&entry.url), &entry.url, &entry.commit) {
            return Ok(None);
        }
        let dir = self.repo_dir(&entry.url);
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            return Ok(None);
        }
        let Ok(repo) = open_cache_repo(&dir) else {
            return Ok(None);
        };
        Ok(repo
            .has_commit(&entry.commit)
            .unwrap_or(false)
            .then_some(repo))
    }

    /// `entry`'s cache repository, made when it isn't there yet, in the
    /// object format of `like` (a full commit id: 64 hex is SHA-256).
    fn cache_repo(&self, entry: &Row, like: &str) -> Result<SourceRepo, GraphError> {
        let failed = |e: io::Error| {
            GraphError::failure(Code::IoWriteFailed, format!("the source cache: {e}"))
        };
        self.cache_root().map_err(failed)?;
        let repos = self.cache.join("repos");
        cache::ensure_dir(&repos).map_err(|e| failed(io::Error::other(e.to_string())))?;
        self.cache_root().map_err(failed)?;
        let dir = self.repo_dir(&entry.url);
        mdkg_git::source::ensure_bare(&dir, like.len() == 64).map_err(failed)?;
        open_cache_repo(&dir).map_err(|e| read_failed("the source cache", e))
    }

    /// Makes `entry`'s locked commit readable here with no network: a
    /// network fetch of its `ref` (or `HEAD`), then of the commit by id
    /// if that didn't bring it, into a staging repository, kept when it's
    /// whole ([`Sources::staged_fetch`]). `false` when the commit was
    /// fetched already, and nothing was fetched. A remote without the
    /// commit is an error.
    pub fn fetch_locked(&self, entry: &Row) -> Result<bool, GraphError> {
        if self.fetched(entry) {
            return Ok(false);
        }
        let url = self.allowed_url(entry)?;
        self.staged_fetch(entry, |stage| {
            let has = |repo: &SourceRepo| {
                repo.has_commit(&entry.commit)
                    .map_err(|e| read_failed("the source cache", e))
            };
            let tip = format!(
                "+{}:{}",
                entry.tracked_ref().unwrap_or("HEAD"),
                mdkg_git::source::TIP_REF
            );
            let by_tip = git_fetch(stage.common_dir(), url, &[tip], self.limits.protocols);
            if by_tip.is_err() || !has(stage)? {
                let by_id = format!("+{c}:{}{c}", mdkg_git::source::PIN_PREFIX, c = entry.commit);
                let fetched = git_fetch(stage.common_dir(), url, &[by_id], self.limits.protocols);
                if !has(stage)? {
                    let why = fetched
                        .err()
                        .or(by_tip.err())
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default();
                    return Err(GraphError::failure(
                        Code::IoGitFailed,
                        format!(
                            "{} doesn't have commit {}, or couldn't be reached{why}",
                            source_lock::shown_url(url),
                            entry.commit
                        ),
                    ));
                }
            }
            Ok(entry.commit.clone())
        })?;
        Ok(true)
    }

    /// Fetches `rev` from `entry`'s URL into a staging repository, kept
    /// when it's whole ([`Sources::staged_fetch`]): a full commit id, or a
    /// branch or tag (default the row's `ref`, else `HEAD`). The commit it
    /// names.
    pub fn fetch_rev(&self, entry: &Row, rev: Option<&str>) -> Result<String, GraphError> {
        let rev = rev.or(entry.tracked_ref()).unwrap_or("HEAD");
        if source_lock::full_commit(rev) {
            let target = Row {
                commit: rev.to_string(),
                ..entry.clone()
            };
            self.fetch_locked(&target)?;
            return Ok(rev.to_string());
        }
        if rev != "HEAD" && !source_lock::valid_ref(rev) {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                format!("{rev:?} isn't a full commit id, a branch or a tag"),
            ));
        }
        let url = self.allowed_url(entry)?;
        let tip_ref = mdkg_git::source::TIP_REF;
        self.staged_fetch(entry, |stage| {
            git_fetch(
                stage.common_dir(),
                url,
                &[format!("+{rev}:{tip_ref}")],
                self.limits.protocols,
            )?;
            stage
                .ref_commit(tip_ref)
                .map_err(|e| read_failed("the source cache", e))?
                .ok_or_else(|| {
                    GraphError::failure(
                        Code::IoGitFailed,
                        format!("{} gave nothing for {rev}", source_lock::shown_url(url)),
                    )
                })
        })
    }

    /// Runs one fetch, `fetch`, into a staging repository of its own
    /// beside `entry`'s cache repository (made when it isn't there),
    /// borrowing its objects; `fetch` returns the commit it brought. Then,
    /// with the whole cache within `sources.limits.max_cache_bytes`
    /// (`source.cache_full` otherwise, the staged objects dropped), moves
    /// the staged packs into the cache repository, pins the commit and
    /// writes its manifest, last: until then nothing a reader trusts has
    /// changed. Staging folders a gone process left are removed first.
    fn staged_fetch(
        &self,
        entry: &Row,
        fetch: impl FnOnce(&SourceRepo) -> Result<String, GraphError>,
    ) -> Result<String, GraphError> {
        let main = self.cache_repo(entry, &entry.commit)?;
        let repos = self.cache.join("repos");
        snapshot::clear_stale(&repos);
        let key = url_key(&entry.url);
        let stage = Stage::new(
            &repos,
            &key,
            main.object_format() == "sha256",
            &main.common_dir().join("objects"),
        )
        .map_err(write_failed)?;
        let staged =
            SourceRepo::open(stage.dir()).map_err(|e| read_failed("the source cache", e))?;
        let commit = fetch(&staged)?;
        drop(staged);
        let total =
            snapshot::folder_bytes(&self.cache).map_err(|e| read_failed("the source cache", e))?;
        if total > self.limits.max_cache_bytes {
            return Err(GraphError::failure(
                Code::SourceCacheFull,
                format!(
                    "fetching {} would make the source cache {total} bytes, over sources.limits.max_cache_bytes ({}); nothing was kept",
                    source_lock::shown_url(&entry.url),
                    self.limits.max_cache_bytes
                ),
            ));
        }
        let added =
            snapshot::folder_bytes(stage.dir()).map_err(|e| read_failed("the source cache", e))?;
        mdkg_git::source::adopt_objects(stage.dir(), main.common_dir()).map_err(write_failed)?;
        drop(stage);
        // Opened again, so it sees the packs just moved in.
        let main = open_cache_repo(&self.repo_dir(&entry.url))
            .map_err(|e| read_failed("the source cache", e))?;
        pin(&main, &commit)?;
        if !snapshot::has(&self.cache, &key, &entry.url, &commit) {
            snapshot::write(&self.cache, &key, &entry.url, &commit, added)
                .map_err(|e| write_failed(io::Error::other(e.to_string())))?;
        }
        Ok(commit)
    }

    /// The commit `entry`'s `ref` (or `HEAD`) is at on its remote now,
    /// asked over the network with nothing fetched; `None` when the
    /// remote has no such ref.
    pub fn remote_commit(&self, entry: &Row) -> Result<Option<String>, GraphError> {
        let url = self.allowed_url(entry)?;
        let repo = self.cache_repo(entry, &entry.commit)?;
        git_remote_commit(
            repo.common_dir(),
            url,
            entry.tracked_ref().unwrap_or("HEAD"),
            self.limits.protocols,
        )
    }

    /// Where git fetches `entry` from, when `sources.protocols` allows its
    /// transport; `source.protocol_refused` otherwise, before any process
    /// starts.
    fn allowed_url<'a>(&self, entry: &'a Row) -> Result<&'a str, GraphError> {
        let url = fetch_url(entry)?;
        let transport = Transports::of_url(url).unwrap_or("an unknown transport");
        if self.limits.protocols.allows(transport) {
            return Ok(url);
        }
        let allowed = self.limits.protocols.names();
        Err(GraphError::failure(
            Code::SourceProtocolRefused,
            format!(
                "{} is fetched over {transport}, which sources.protocols doesn't allow (it allows {})",
                source_lock::shown_url(url),
                if allowed.is_empty() {
                    "none".to_string()
                } else {
                    allowed.join(", ")
                }
            ),
        ))
    }

    /// The bytes `path` names in `entry` at `commit`, from wherever this
    /// machine has that commit (its repository, or its cache repository),
    /// not kept in the cache: for comparing two commits of one row.
    pub fn read_at(&self, entry: &Row, commit: &str, path: &str) -> Result<Resolution, GraphError> {
        let at = Row {
            commit: commit.to_string(),
            ..entry.clone()
        };
        if let Some(dir) = at
            .file_path()
            .map(Path::new)
            .filter(|dir| std::fs::symlink_metadata(dir).is_ok())
        {
            let repo =
                SourceRepo::open(dir).map_err(|e| read_failed("the source repository", e))?;
            if repo.has_commit(commit).unwrap_or(false) {
                return self.read_from(&repo, commit, path);
            }
        }
        match self.fetched_repo(&at)? {
            Some(repo) => self.read_from(&repo, commit, path),
            None => Ok(Resolution::NotCached),
        }
    }

    /// Refuses a cache whose `mdkg` or `mdkg/sources` folder is anything
    /// but a real folder (a link to elsewhere above all), so nothing is
    /// read or written outside the common dir. `false` when the cache
    /// isn't there yet.
    fn cache_root(&self) -> io::Result<bool> {
        let mut at = self.common.clone();
        for part in CACHE_DIR.split('/') {
            at.push(part);
            match std::fs::symlink_metadata(&at) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "{} isn't a folder (a link or file is there); the source cache isn't used",
                        at.display()
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// `.`: the worktree's files at `path`, as they are now.
    fn read_worktree(&self, path: &str) -> Result<Resolution, GraphError> {
        let files = match worktree_files(&self.top, path, &self.limits) {
            Ok(Some(files)) => files,
            Ok(None) => return Ok(Resolution::NoPath),
            Err(e) => return Err(read_failed(path, e)),
        };
        let digest = digest_of(&files)?;
        Ok(Resolution::Found(Target {
            commit: None,
            files,
            digest,
            cached: false,
        }))
    }

    fn read_from(
        &self,
        repo: &SourceRepo,
        commit: &str,
        path: &str,
    ) -> Result<Resolution, GraphError> {
        let found = repo
            .read(commit, path, &self.limits.bounds())
            .map_err(|e| read_failed(path, e))?;
        let files = match found {
            Found::Files(files) => files,
            Found::NoCommit => return Ok(Resolution::NoCommit),
            Found::NoPath => return Ok(Resolution::NoPath),
        };
        let files: Vec<File> = files.into_iter().map(file_of).collect::<Result<_, _>>()?;
        let digest = digest_of(&files)?;
        Ok(Resolution::Found(Target {
            commit: Some(commit.to_string()),
            files,
            digest,
            cached: false,
        }))
    }

    /// The target the cache keeps under `key`, checked whole; `None` for a
    /// miss or anything that doesn't check out. A kept target over a read
    /// bound (lowered since it was kept) is `source.too_large`, as reading
    /// it from its repository would be.
    fn cached(
        &self,
        key: &str,
        commit: &str,
        name: &str,
        path: &str,
    ) -> Result<Option<Target>, GraphError> {
        let over = |what: String| {
            Err(read_failed(
                &format!("source {name}"),
                too_large(format!("{path} {what}")),
            ))
        };
        let Some(listed) = self.cached_record(key, commit) else {
            return Ok(None);
        };
        let (digest, listed) = listed;
        if listed.len() as u64 > self.limits.max_files {
            return over(format!(
                "has {} files, over sources.limits.max_files ({})",
                listed.len(),
                self.limits.max_files
            ));
        }
        let mut files = Vec::with_capacity(listed.len());
        let mut total = 0u64;
        for f in &listed {
            let Some((file_path, mode, sha)) = cached_file(f) else {
                return Ok(None);
            };
            let rel = format!("blobs/{}", sha.hex());
            if cache::confined(&self.cache, &rel).is_err() {
                return Ok(None);
            }
            let at = self.cache.join(&rel);
            let size = match std::fs::symlink_metadata(&at) {
                Ok(m) if m.is_file() => m.len(),
                _ => return Ok(None),
            };
            if size > self.limits.max_file_bytes {
                return over(format!(
                    "holds a {size}-byte file, over sources.limits.max_file_bytes ({})",
                    self.limits.max_file_bytes
                ));
            }
            total = total.saturating_add(size);
            if total > self.limits.max_target_bytes {
                return over(format!(
                    "is over sources.limits.max_target_bytes ({})",
                    self.limits.max_target_bytes
                ));
            }
            let Ok(Some((bytes, _))) = cache::read_regular(&at, self.limits.max_file_bytes) else {
                return Ok(None);
            };
            if Digest::of_bytes(&bytes) != sha {
                return Ok(None);
            }
            files.push(File {
                path: file_path,
                mode,
                bytes,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let whole = digest_of(&files).is_ok_and(|d| d == digest);
        Ok(whole.then(|| Target {
            commit: Some(commit.to_string()),
            files,
            digest,
            cached: true,
        }))
    }

    /// The record the cache keeps under `key` for `commit`: its digest and
    /// its file list; `None` for a miss or a record that doesn't parse.
    fn cached_record(&self, key: &str, commit: &str) -> Option<(Digest, Vec<Value>)> {
        let record_path = self.cache.join("targets").join(format!("{key}.json"));
        cache::confined(&self.cache, &format!("targets/{key}.json")).ok()?;
        let (bytes, _) = cache::read_regular(&record_path, MAX_RECORD_BYTES).ok()??;
        let record: Value = serde_json::from_slice(&bytes).ok()?;
        if record.get("v")?.as_u64()? != 1 || record.get("commit")?.as_str()? != commit {
            return None;
        }
        let digest = Digest::parse(record.get("digest")?.as_str()?)?;
        Some((digest, record.get("files")?.as_array()?.clone()))
    }

    /// Keeps a target read from its source: each file by content, then
    /// its record, each written whole (a temporary file, synced, renamed)
    /// and read-only. Two worktrees keeping one target write the same
    /// bytes. A record already holding these bytes isn't written again.
    fn keep(&self, key: &str, path: &str, target: &Target) -> cache::Result<()> {
        self.cache_root()?;
        cache::ensure_dir(&self.cache)?;
        self.cache_root()?;
        let mut listed = Vec::with_capacity(target.files.len());
        for file in &target.files {
            let sha = Digest::of_bytes(&file.bytes);
            let rel = format!("blobs/{}", sha.hex());
            let have = cache::confined(&self.cache, &rel).is_ok()
                && matches!(
                    cache::read_regular(&self.cache.join(&rel), self.limits.max_file_bytes),
                    Ok(Some((ref bytes, _))) if Digest::of_bytes(bytes) == sha
                );
            if !have {
                put(&self.cache, &rel, &file.bytes)?;
            }
            listed.push(json!({
                "path_hex": to_hex(&file.path),
                "mode": file.mode.as_str(),
                "sha256": sha.to_string(),
            }));
        }
        let record = json!({
            "v": 1,
            "commit": target.commit,
            "path": path,
            "digest": target.digest.to_string(),
            "files": listed,
        });
        let mut bytes = serde_json::to_vec_pretty(&record).map_err(io::Error::other)?;
        bytes.push(b'\n');
        let rel = format!("targets/{key}.json");
        let same = cache::confined(&self.cache, &rel).is_ok()
            && matches!(
                cache::read_regular(&self.cache.join(&rel), MAX_RECORD_BYTES),
                Ok(Some((ref have, _))) if *have == bytes
            );
        if same {
            return Ok(());
        }
        put(&self.cache, &rel, &bytes)
    }
}

/// The files at `path` in the worktree `top`, sorted; `None` when there's
/// nothing there. As git would hold them: a link is read as a link (its
/// target path), never followed, and a `.git` entry is skipped; a path
/// that leads through a link or a file finds nothing. Anything but a file,
/// folder or link (a FIFO, a socket) is refused, as is a target over the
/// limits, checked from each file's size before it's read.
fn worktree_files(top: &Path, path: &str, limits: &Limits) -> io::Result<Option<Vec<File>>> {
    let bad = path.is_empty()
        || path.contains(['\0', '\\'])
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == ".." || p == ".git");
    if bad {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{path:?} isn't a path in the source: relative, with plain parts"),
        ));
    }
    let parts: Vec<&str> = path.split('/').collect();
    let mut at = top.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    at.push(parts[parts.len() - 1]);
    let meta = match std::fs::symlink_metadata(&at) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    let mut total = 0u64;
    if !meta.is_dir() {
        files.push(worktree_file(&at, Vec::new(), &meta, limits, &mut total)?);
        return Ok(Some(files));
    }
    let mut todo = vec![(at, Vec::new())];
    while let Some((dir, prefix)) = todo.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if name == b".git" {
                continue;
            }
            let mut rel: Vec<u8> = prefix.clone();
            if !rel.is_empty() {
                rel.push(b'/');
            }
            rel.extend_from_slice(name);
            let full = entry.path();
            let meta = std::fs::symlink_metadata(&full)?;
            if meta.is_dir() {
                todo.push((full, rel));
                continue;
            }
            if files.len() as u64 >= limits.max_files {
                return Err(too_large(format!(
                    "the target has more than {} files",
                    limits.max_files
                )));
            }
            files.push(worktree_file(&full, rel, &meta, limits, &mut total)?);
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Some(files))
}

/// One worktree file, link or not, checked against the limits first.
fn worktree_file(
    full: &Path,
    rel: Vec<u8>,
    meta: &std::fs::Metadata,
    limits: &Limits,
    total: &mut u64,
) -> io::Result<File> {
    let shown = || full.display().to_string();
    let size = meta.len();
    if size > limits.max_file_bytes {
        return Err(too_large(format!(
            "{} is {size} bytes, over the {} allowed for one file",
            shown(),
            limits.max_file_bytes
        )));
    }
    *total = total.saturating_add(size);
    if *total > limits.max_target_bytes {
        return Err(too_large(format!(
            "the target is over the {} bytes allowed",
            limits.max_target_bytes
        )));
    }
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(full)?;
        return Ok(File {
            path: rel,
            mode: Mode::Link,
            bytes: target.as_os_str().as_encoded_bytes().to_vec(),
        });
    }
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "{} isn't a file, folder or link; it isn't read",
            shown()
        )));
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(full)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(io::Error::other(format!("{} isn't a file", shown())));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(limits.max_file_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limits.max_file_bytes {
        return Err(too_large(format!(
            "{} grew over the {} allowed for one file",
            shown(),
            limits.max_file_bytes
        )));
    }
    let mode = if opened.permissions().mode() & 0o100 != 0 {
        Mode::Executable
    } else {
        Mode::Regular
    };
    Ok(File {
        path: rel,
        mode,
        bytes,
    })
}

/// One node's source keys, as `validate` found them.
#[derive(Debug, Clone)]
pub struct Use {
    /// The node file, relative to the graph root.
    pub path: String,
    pub qid: String,
    pub source: mdkg_format::source::Source,
}

/// `validate`'s source checks, as errors and warnings: the lock at `root`
/// whenever it's there, then each node in `uses` against its target, read
/// from the checkout `top` and the source cache. Never touches the network
/// and starts no process.
///
/// - `source.unknown`: no name, or one that's neither `.` nor a lock row.
/// - `source.bad_digest`: no digest, or one that isn't `sha256:<hex>`.
/// - `source.missing_path`: no path, or one that names nothing.
/// - `source.missing_anchor`: an anchor that names no heading or lines of
///   a one-file target ([`mdkg_format::source_anchor`]).
/// - `source.drift`: the target's digest isn't the node's.
/// - `source.not_cached` (a warning): the target can't be read here.
/// - `source.machine_local` (a warning): a local repository outside this
///   one.
/// - `io.write_failed` (a warning): the cache couldn't keep a target read
///   from its repository; the bytes read are still checked.
pub fn check(
    root: &Path,
    top: &Path,
    limits: Limits,
    uses: &[Use],
) -> (Vec<Diagnostic>, Vec<Diagnostic>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let lock = match read_lock(root) {
        Ok(lock) => lock,
        Err(e) => {
            errors.push(*e.diagnostic);
            return (errors, warnings);
        }
    };
    if uses.is_empty() {
        return (errors, warnings);
    }
    let sources = match Sources::with_lock(lock, top, limits).map(Sources::without_cache_writes) {
        Ok(sources) => sources,
        Err(e) => {
            for u in uses {
                warnings.push(on(
                    Diagnostic::warning(
                        Code::SourceNotCached,
                        format!("sources can't be read here: {}", e.diagnostic.message),
                    ),
                    u,
                ));
            }
            return (errors, warnings);
        }
    };
    for u in uses {
        sources.check_one(u, &mut errors, &mut warnings);
    }
    (errors, warnings)
}

fn on(d: Diagnostic, u: &Use) -> Diagnostic {
    d.at(u.path.clone(), None).for_node(u.qid.clone())
}

/// One node's source checks, as [`check`] makes them, with the target
/// read when there was one.
#[derive(Debug, Clone, Default)]
pub struct Checked {
    pub errors: Vec<Diagnostic>,
    pub warnings: Vec<Diagnostic>,
    /// The target as read now: from the worktree for `.`, else the
    /// locked commit or the cache.
    pub target: Option<Target>,
}

impl Sources {
    fn check_one(&self, u: &Use, errors: &mut Vec<Diagnostic>, warnings: &mut Vec<Diagnostic>) {
        let checked = self.check_use(u);
        errors.extend(checked.errors);
        warnings.extend(checked.warnings);
    }

    /// `validate`'s checks of one node's source keys ([`check`]), and the
    /// target they read. Never touches the network and starts no process.
    pub fn check_use(&self, u: &Use) -> Checked {
        let mut checked = Checked::default();
        self.check_into(u, &mut checked);
        checked
    }

    fn check_into(&self, u: &Use, checked: &mut Checked) {
        use mdkg_format::source::{DIGEST, NAME, PATH};
        let Checked {
            errors,
            warnings,
            target: read,
        } = checked;
        let error = |code: Code, message: String| on(Diagnostic::error(code, message), u);
        let Some(name) = u.source.name.as_deref() else {
            errors.push(error(Code::SourceUnknown, format!("{NAME} is missing")));
            return;
        };
        let Some(path) = u.source.path.as_deref() else {
            errors.push(error(Code::SourceMissingPath, format!("{PATH} is missing")));
            return;
        };
        let recorded = match u.source.digest.as_deref() {
            None => {
                errors.push(error(Code::SourceBadDigest, format!("{DIGEST} is missing")));
                None
            }
            Some(text) => {
                let parsed = Digest::parse(text);
                if parsed.is_none() {
                    errors.push(error(
                        Code::SourceBadDigest,
                        format!("{DIGEST} {text:?} isn't sha256: and 64 lowercase hex digits"),
                    ));
                }
                parsed
            }
        };
        if name != source_lock::THIS {
            let Some(row) = self.lock.get(name) else {
                errors.push(
                    error(
                        Code::SourceUnknown,
                        format!("source {name:?} isn't in {}", source_lock::PATH),
                    )
                    .with_hint("add the source to the lock, or name `.` for this repository"),
                );
                return;
            };
            if let Some(dir) = row.file_path()
                && !Path::new(dir).starts_with(&self.top)
            {
                warnings.push(on(
                    Diagnostic::warning(
                        Code::SourceMachineLocal,
                        format!("source {name} is {dir}, a repository only this machine has"),
                    ),
                    u,
                ));
            }
        }
        let target = match self.read_target(name, path) {
            Ok((found, Err(e))) => {
                warnings.push(on(
                    Diagnostic::warning(
                        Code::IoWriteFailed,
                        format!("the source cache couldn't keep {name}:{path}: {e}"),
                    ),
                    u,
                ));
                found
            }
            Ok((found, Ok(()))) => found,
            Err(e) => {
                let code = match e.diagnostic.code {
                    Code::SourceTooLarge => Code::SourceTooLarge,
                    _ => Code::IoReadFailed,
                };
                errors.push(on(Diagnostic::error(code, e.diagnostic.message.clone()), u));
                return;
            }
        };
        let target = match target {
            Resolution::Found(target) => target,
            Resolution::Unknown => {
                errors.push(error(
                    Code::SourceUnknown,
                    format!("source {name:?} is unknown"),
                ));
                return;
            }
            Resolution::NotCached => {
                warnings.push(on(
                    Diagnostic::warning(
                        Code::SourceNotCached,
                        format!("source {name}'s repository isn't here and the cache doesn't hold {path}"),
                    )
                    .with_hint(format!("run `{BIN} source fetch {name}`")),
                    u,
                ));
                return;
            }
            Resolution::NoCommit => {
                warnings.push(on(
                    Diagnostic::warning(
                        Code::SourceNotCached,
                        format!("source {name}'s repository doesn't have its locked commit"),
                    ),
                    u,
                ));
                return;
            }
            Resolution::NoPath => {
                errors.push(error(
                    Code::SourceMissingPath,
                    format!("source {name} has nothing at {path}"),
                ));
                return;
            }
        };
        if let Some(text) = u.source.anchor.as_deref() {
            let missing = |why: String| error(Code::SourceMissingAnchor, why);
            match source_anchor::Anchor::parse(text) {
                None => errors.push(missing(format!(
                    "anchor {text:?} isn't a heading slug or a line range (L<n> or L<a>-L<b>)"
                ))),
                Some(_) if !(target.files.len() == 1 && target.files[0].path.is_empty()) => {
                    errors.push(missing(format!(
                        "anchor {text:?} names a place in one file, but {path} is a folder"
                    )));
                }
                Some(anchor) => {
                    let body = String::from_utf8_lossy(&target.files[0].bytes);
                    if source_anchor::find(&body, &anchor).is_none() {
                        errors.push(missing(format!("{path} has no {text:?}")));
                    }
                }
            }
        }
        let drifted = recorded.filter(|recorded| *recorded != target.digest);
        let current = target.digest.clone();
        *read = Some(target);
        if let Some(recorded) = drifted {
            errors.push(
                error(
                    Code::SourceDrift,
                    format!(
                        "{name}:{path} changed: its digest is {current}, the node records {recorded}"
                    ),
                )
                .with_hint(format!(
                    "check the node still holds for the new text, then set {DIGEST} to {current}"
                )),
            );
        }
    }
}

/// Writes a cache file whole and read-only, replacing whatever file was
/// there.
fn put(root: &Path, rel: &str, bytes: &[u8]) -> cache::Result<()> {
    cache::place(root, rel, bytes, "100644", None, &mut |_: Placed| Ok(())).map(|_| ())
}

/// The cache key of a commit's target: the sha256 of the commit and the
/// path, so one target read through two source names is kept once.
fn target_key(commit: &str, path: &str) -> String {
    Digest::of_bytes(format!("mdkg-source-target 1\0{commit}\0{path}").as_bytes())
        .hex()
        .to_string()
}

fn file_of(f: SourceFile) -> Result<File, GraphError> {
    let mode = Mode::from_git(f.mode).ok_or_else(|| {
        GraphError::failure(
            Code::IoReadFailed,
            format!("a source file has mode {}, which isn't read", f.mode),
        )
    })?;
    Ok(File {
        path: f.path,
        mode,
        bytes: f.bytes,
    })
}

/// The tree-manifest digest of a target's files.
pub fn digest_of(files: &[File]) -> Result<Digest, GraphError> {
    let entries: Vec<Entry> = files
        .iter()
        .map(|f| Entry::of(f.path.clone(), f.mode, &f.bytes))
        .collect();
    source_digest::digest(&entries)
        .map_err(|e| GraphError::failure(Code::IoReadFailed, format!("a source target: {e}")))
}

/// Fetches `refspecs` from `url` (an `https://` or `ssh://` URL, or a
/// local repository's absolute path) into the bare repository `dir`,
/// through the hardened runner with the source fetch opt-in: no hook, no
/// submodule, https, ssh and local paths only, every object checked, no
/// tags, no `FETCH_HEAD`, of the `allowed` transports. Only on an
/// explicit fetch, outdated or update.
pub fn git_fetch(
    dir: &Path,
    url: &str,
    refspecs: &[String],
    allowed: Transports,
) -> Result<(), GraphError> {
    let out = mdkg_git::bare_command(dir)
        .source_fetch(allowed)
        .args(mdkg_git::source::FETCH_ARGS)
        .arg(url)
        .args(refspecs)
        .run(None)
        .map_err(|e| {
            GraphError::failure(
                Code::IoGitFailed,
                format!("fetching {}: {e}", source_lock::shown_url(url)),
            )
        })?;
    if out.status.success() {
        return Ok(());
    }
    Err(GraphError::failure(
        Code::IoGitFailed,
        format!(
            "fetching {} failed: {}",
            source_lock::shown_url(url),
            mdkg_git::source::last_words(&out.stderr)
        ),
    ))
}

/// The commit `url`'s branch or tag `name` (or `HEAD`) is at now, from
/// `git ls-remote` through the runner [`git_fetch`] uses, run in the bare
/// repository `dir`, with nothing fetched. `None` when the remote has no
/// such ref.
pub fn git_remote_commit(
    dir: &Path,
    url: &str,
    name: &str,
    allowed: Transports,
) -> Result<Option<String>, GraphError> {
    let out = mdkg_git::bare_command(dir)
        .source_fetch(allowed)
        .args(["ls-remote", "--end-of-options", url, name])
        // An annotated tag's commit is on its peeled line, which a
        // pattern of the tag's own name doesn't match.
        .args((name != "HEAD").then(|| format!("{name}^{{}}")))
        .run(None)
        .map_err(|e| {
            GraphError::failure(
                Code::IoGitFailed,
                format!("asking {}: {e}", source_lock::shown_url(url)),
            )
        })?;
    if !out.status.success() {
        return Err(GraphError::failure(
            Code::IoGitFailed,
            format!(
                "asking {} for {name} failed: {}",
                source_lock::shown_url(url),
                mdkg_git::source::last_words(&out.stderr)
            ),
        ));
    }
    Ok(mdkg_git::source::ls_remote_commit(&out.stdout, name))
}

/// The key of a source URL in the cache: the sha256 of the URL, so two
/// names of one URL share a cache repository and its manifests.
fn url_key(url: &str) -> String {
    Digest::of_bytes(format!("mdkg-source-repo 1\0{url}").as_bytes())
        .hex()
        .to_string()
}

/// Where git fetches `entry` from.
fn fetch_url(entry: &Row) -> Result<&str, GraphError> {
    entry.fetch_url().ok_or_else(|| {
        GraphError::usage(
            Code::ConfigInvalid,
            format!(
                "{} isn't a URL a source is fetched from",
                source_lock::shown_url(&entry.url)
            ),
        )
    })
}

/// The cache repository at `dir`, a bare repository whose common folder
/// is `dir` itself: one whose `commondir` names another repository is
/// refused, so a fetch never moves packs or pins a commit outside the
/// cache.
fn open_cache_repo(dir: &Path) -> io::Result<SourceRepo> {
    let repo = SourceRepo::open(dir)?;
    if repo.common_dir() != std::fs::canonicalize(dir)? {
        return Err(io::Error::other(format!(
            "{} names another repository's folder as its own; the source cache isn't used",
            dir.display()
        )));
    }
    Ok(repo)
}

/// One file a kept target's record lists: its path, mode and digest.
fn cached_file(f: &Value) -> Option<(Vec<u8>, Mode, Digest)> {
    Some((
        from_hex(f.get("path_hex")?.as_str()?)?,
        Mode::from_git(f.get("mode")?.as_str()?)?,
        Digest::parse(f.get("sha256")?.as_str()?)?,
    ))
}

fn pin(repo: &SourceRepo, commit: &str) -> Result<(), GraphError> {
    repo.pin(commit)
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("the source cache: {e}")))
}

/// A worktree target over a bound: refused whole.
fn too_large(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, message)
}

/// A failed read: `source.too_large` when it went over a bound,
/// `io.read_failed` otherwise.
fn read_failed(what: &str, e: io::Error) -> GraphError {
    let code = if e.kind() == io::ErrorKind::FileTooLarge {
        Code::SourceTooLarge
    } else {
        Code::IoReadFailed
    };
    GraphError::failure(code, format!("{what}: {e}"))
}

fn write_failed(e: io::Error) -> GraphError {
    GraphError::failure(Code::IoWriteFailed, format!("the source cache: {e}"))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_read_from_the_config_with_defaults() {
        let d = Limits::default();
        assert_eq!(Limits::from_config(&json!({})), d);
        let set = json!({"sources": {"limits": {"max_file_bytes": 10, "max_files": 0}}});
        let l = Limits::from_config(&set);
        assert_eq!(l.max_file_bytes, 10);
        assert_eq!(l.max_files, d.max_files, "0 isn't a limit");
        assert_eq!(l.max_target_bytes, d.max_target_bytes);
        assert_eq!(l.max_history, 10_000);
        let walk = json!({"sources": {"limits": {"max_history": 5}}});
        assert_eq!(Limits::from_config(&walk).max_history, 5);
        assert_eq!(d.max_cache_bytes, 1 << 30);
        assert_eq!(d.protocols, Transports::ALL);
        let fetch = json!({"sources": {"limits": {"max_cache_bytes": 4096}, "protocols": ["ssh", "gopher"]}});
        let l = Limits::from_config(&fetch);
        assert_eq!(l.max_cache_bytes, 4096);
        assert_eq!(
            l.protocols.names(),
            ["ssh"],
            "an unknown name allows nothing"
        );
        let null = json!({"sources": {"protocols": null}});
        assert_eq!(Limits::from_config(&null).protocols, Transports::ALL);
        let odd = json!({"sources": {"protocols": "https"}});
        assert_eq!(
            Limits::from_config(&odd).protocols.names(),
            Vec::<&str>::new(),
            "anything but a list allows none"
        );
    }

    #[test]
    fn hex_round_trips() {
        let bytes = b"a b\n\xff/\x00".to_vec();
        assert_eq!(from_hex(&to_hex(&bytes)), Some(bytes));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }
}
