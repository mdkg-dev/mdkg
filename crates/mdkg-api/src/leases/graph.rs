//! Shared graph-file reads and the existing ref-mode context. The CLI's
//! bind/replay and record/publish paths keep their write callbacks; all
//! callers use these same read types and the same command binding.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mdkg_coord::{Scope, Source};
use mdkg_coord_sqlite::git as raw;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::refwrite::{self, GraphLock, LockMode, RefWriter};
use mdkg_graph::{
    GraphError,
    cache::{self, Cache},
    graphref::{self, GraphRef},
};

/// A `graph.*` error. The code is the edd's; until the registry has it,
/// the nearest registered code carries it, and the message names it.
pub fn graph_error(code: &'static str, message: impl Into<String>) -> GraphError {
    let message = message.into();
    match Code::parse(code) {
        // The graph moved under the write: a coordination conflict (exit 5,
        // re-read and retry), not a failure.
        Some(c @ (Code::GraphWriteStale | Code::GraphWriteContended)) => {
            GraphError::conflict(c, message)
        }
        Some(c) => GraphError::failure(c, message),
        None => GraphError::failure(Code::IoGitFailed, format!("{code}: {message}")),
    }
}

/// A `graph.*` note, as [`graph_error`] spells it.
pub fn graph_info(code: &'static str, message: impl Into<String>) -> Diagnostic {
    let message = message.into();
    match Code::parse(code) {
        Some(c) => Diagnostic::new(c, Severity::Info, message),
        None => Diagnostic::new(
            Code::IoGitFailed,
            Severity::Info,
            format!("{code}: {message}"),
        ),
    }
}

/// A `graph.*` warning, as [`graph_error`] spells it.
pub fn graph_warning(code: &'static str, message: impl Into<String>) -> Diagnostic {
    let message = message.into();
    match Code::parse(code) {
        Some(c) => Diagnostic::warning(c, message),
        None => Diagnostic::warning(Code::IoGitFailed, format!("{code}: {message}")),
    }
}

pub fn from_ref(e: graphref::Error) -> GraphError {
    graph_error(e.code, e.message)
}

pub fn from_write(e: refwrite::Error) -> GraphError {
    let code = e.code();
    let error = graph_error(code, e.to_string());
    match code {
        "graph.write_stale" => {
            error.with_hint("the graph changed under your lease: re-read the node and retry")
        }
        "graph.write_contended" => error.with_hint("the graph ref kept moving: run it again"),
        _ => error,
    }
}

/// One command's ref-mode binding.
#[derive(Debug)]
pub struct RefMode {
    pub graph: GraphRef,
    /// The invoking checkout's top folder (code paths, the store).
    pub checkout: PathBuf,
    pub cache: Cache,
    /// The graph-owned folders, repository-relative (`.mdkg`, ...).
    pub paths: Vec<String>,
    /// The graph id the tip holds.
    pub graph_id: String,
    /// The manifest commit C the cache holds.
    pub commit: Mutex<String>,
    /// The shared lock a reader holds while the cache is at the tip; a
    /// write session gives it up for the exclusive one.
    pub shared: Mutex<Option<GraphLock>>,
}

impl RefMode {
    /// The resolved read context of the common binder's verified cache,
    /// and the shared lock it was verified under, which the caller keeps
    /// for the operation.
    pub(crate) fn from_current(
        checkout: &Path,
        current: mdkg_graph::cache::Current,
    ) -> Result<(Arc<Self>, GraphLock), GraphError> {
        let graph = graphref::resolve(checkout)
            .map_err(from_ref)?
            .ok_or_else(|| {
                graph_error(
                    "graph.ref_invalid",
                    "the bound cache's checkout names no graph ref",
                )
            })?;
        if graph.name != current.graph_ref {
            return Err(graph_error(
                "graph.write_stale",
                "the configured graph ref changed during binding",
            ));
        }
        // A repository-root graph registered in a folder ref mode doesn't
        // read is refused as the full binding refuses it: a current cache
        // doesn't make that registration readable. The cache is at the
        // tip, so its commit is where the graph's config is.
        crate::config::root_graph_folder(checkout, &graph, Some(&current.manifest.commit))?;
        let authority =
            graphref::config_at(checkout, &current.manifest.commit).map_err(from_ref)?;
        graph
            .check_identity(&authority.graph_id)
            .map_err(from_ref)?;
        let config = mdkg_graph::config::from_snapshot(authority.config)?;
        let paths = graphref::graph_paths(&config).map_err(from_ref)?;
        let mut expected = paths.clone();
        expected.sort();
        let mut held = current.manifest.paths.clone();
        held.sort();
        if expected != held {
            return Err(graph_error(
                "graph.cache_edit",
                "the bound cache's paths differ from its committed config",
            ));
        }
        let mode = Arc::new(Self {
            graph,
            checkout: checkout.to_path_buf(),
            cache: current.cache,
            paths,
            graph_id: authority.graph_id,
            commit: Mutex::new(current.manifest.commit),
            // The common binder puts the read's lock here, where a write
            // session gives it up (`Graph::bind_current_files`).
            shared: Mutex::new(None),
        });
        Ok((mode, current.lock))
    }

    /// `git <args>` (with `input` on its standard input) against the
    /// clone, as the invoking checkout's hardened git runs it: answered
    /// in-process where [`mdkg_git::plumbing::answer`] answers it, so a
    /// graph write's reads start no `git`, else run by git.
    pub fn git_output(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> io::Result<std::process::Output> {
        if let Some(out) = mdkg_git::plumbing::answer(&self.graph.common, args, input)? {
            use std::os::unix::process::ExitStatusExt as _;
            return Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw((out.code & 0xff) << 8),
                stdout: out.stdout,
                stderr: Vec::new(),
            });
        }
        raw::command(&self.checkout).args(args).run(input)
    }

    /// `commit`'s subject (`log -1 --format=%s`), read from that one
    /// commit ([`mdkg_git::plumbing::commit_head`]): no ancestor is read.
    /// Empty when there's no such commit, as git prints nothing.
    pub fn subject(&self, commit: &str) -> io::Result<String> {
        Ok(mdkg_git::plumbing::commit_head(&self.checkout, commit)?
            .map(|head| head.subject)
            .unwrap_or_default())
    }

    /// The paths `commit` changed (`diff-tree -r --root`): against its one
    /// parent, read from the commit itself, or as a root commit, each
    /// named so the plumbing answers it in-process
    /// ([`RefMode::git_output`]). No walk.
    pub fn changed(&self, commit: &str) -> io::Result<Vec<String>> {
        let head = mdkg_git::plumbing::commit_head(&self.checkout, commit)?;
        let parents = head.map(|h| h.parents).unwrap_or_default();
        let from = match parents.as_slice() {
            [parent] => parent.as_str(),
            _ => "--root",
        };
        let names = ["-r", "-z", "--no-renames", "--name-only", "--no-commit-id"];
        let args = [&["diff-tree"][..], &names, &[from, commit]].concat();
        let out = self.git_output(&args, None)?;
        Ok(out
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect())
    }

    /// The cache folder, which is the graph root.
    pub fn root(&self) -> &Path {
        self.cache.root()
    }

    /// The commit the cache holds (C).
    pub fn commit(&self) -> String {
        self.commit.lock().map(|c| c.clone()).unwrap_or_default()
    }

    pub fn set_commit(&self, commit: &str) {
        if let Ok(mut c) = self.commit.lock() {
            *c = commit.to_owned();
        }
    }

    /// Whether repository-relative `rel` lies in a graph folder (as scopes
    /// match: ASCII case ignored).
    pub fn holds(&self, rel: &str) -> bool {
        let scope = Scope::new(rel.trim_start_matches("./"));
        self.paths
            .iter()
            .any(|p| Scope::new(p.as_str()).contains(&scope))
    }

    pub fn writer(&self) -> Result<RefWriter, GraphError> {
        if let Some(config) = NATIVE_WRITER_CONFIG.with_borrow(Clone::clone) {
            let tracking = config.tracking.map_err(|why| {
                from_write(refwrite::Error::Invalid(format!(
                    "can't tell whether the graph branch has an upstream: {why}"
                )))
            })?;
            return self
                .binder()?
                .for_call_write(&tracking, &config.commit)
                .map_err(from_write);
        }
        self.graph
            .writer(&self.checkout, LockMode::Local)
            .map_err(from_ref)?
            .with_paths(&self.paths)
            .map_err(from_write)
    }

    /// The writer a command's binding locks and catches the cache up
    /// with ([`mdkg_graph::graphref::GraphRef::binder`]): no git process,
    /// no environment read; any write it makes checks the graph ref
    /// first, as [`RefMode::writer`] checks it on opening.
    pub fn binder(&self) -> Result<RefWriter, GraphError> {
        self.graph
            .binder(&self.checkout, LockMode::Local)
            .map_err(from_ref)?
            .with_paths(&self.paths)
            .map_err(from_write)
    }
}

#[derive(Clone)]
struct NativeWriterConfig {
    /// The caller's Git config files the graph branch's tracking is read
    /// from, absolute; why they couldn't be named or resolved, otherwise.
    tracking: Result<Vec<PathBuf>, String>,
    commit: mdkg_git::plumbing::ident::CommitConfig,
}

// Per thread: a command runs on one thread (MCP runs each call as its own
// process), and tests bind different fixtures side by side.
thread_local! {
    static NATIVE_WRITER_CONFIG: std::cell::RefCell<Option<NativeWriterConfig>> = const { std::cell::RefCell::new(None) };
    static BOUND: std::cell::RefCell<Option<Arc<RefMode>>> = const { std::cell::RefCell::new(None) };
}

/// Use the native ref writer for this checkpoint, with the same tracking
/// protections and configuration inputs as a kernel call's intent replay.
pub(crate) fn with_native_writer<T>(inputs: &crate::CallInputs, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<NativeWriterConfig>);
    impl Drop for Restore {
        fn drop(&mut self) {
            NATIVE_WRITER_CONFIG.replace(self.0.take());
        }
    }
    // The caller's files, each where git reads it from the caller's folder
    // (a relative path from its worktree's top, not from the graph cache
    // this writer runs in). Files the caller couldn't name, or a relative
    // one that can't be resolved, fail the write closed: an upstream set
    // in an unread file would go unseen. Git accepts /dev/null as an
    // explicitly empty global or system file.
    let cwd = inputs.git_commit_config.cwd.as_deref();
    let tracking = match inputs.git_config_files.as_deref() {
        None => Err("the caller's Git config files can't be named".to_owned()),
        Some(files) => files
            .iter()
            .filter(|p| p.as_path() != Path::new("/dev/null"))
            .map(|p| {
                mdkg_git::plumbing::ident::caller_config_path(cwd, p).map_err(|e| e.to_string())
            })
            .collect(),
    };
    let _restore = Restore(NATIVE_WRITER_CONFIG.replace(Some(NativeWriterConfig {
        tracking,
        commit: inputs.git_commit_config.clone(),
    })));
    f()
}

/// The bound ref mode, if any.
pub fn bound() -> Option<Arc<RefMode>> {
    BOUND.with(|b| b.borrow().clone())
}

/// The bound ref mode when `root` is its cache (the graph root `bind`
/// handed the command).
pub fn for_root(root: &Path) -> Option<Arc<RefMode>> {
    let mode = bound()?;
    let same = root == mode.root()
        || std::fs::canonicalize(root)
            .ok()
            .zip(std::fs::canonicalize(mode.root()).ok())
            .is_some_and(|(a, b)| a == b);
    same.then_some(mode)
}

/// Ends the binding (a long-running process between commands; tests).
pub fn unbind() {
    BOUND.with(|b| b.borrow_mut().take());
}

/// The graph-file Git reads: the checkout, or the graph ref cache.
/// from the cache and its manifest commit C in ref mode.
#[derive(Debug)]
pub enum GraphGit<'a> {
    Checkout { top: &'a Path },
    Ref { mode: &'a RefMode },
}

impl GraphGit<'_> {
    /// Files inside `path` (matched as scopes match), repository-relative:
    /// in ref mode, every file the cache holds there, the session's new
    /// files included.
    pub fn files_under(&self, path: &str) -> io::Result<Vec<String>> {
        match self {
            Self::Checkout { top } => raw::files_under(top, path),
            Self::Ref { mode } => {
                let scope = Scope::new(path);
                let mut out = Vec::new();
                for folder in &mode.paths {
                    let f = Scope::new(folder.as_str());
                    if !f.overlaps(&scope) {
                        continue;
                    }
                    walk(mode.root(), folder, &mut |rel| {
                        if scope.contains(&Scope::new(rel)) {
                            out.push(rel.to_owned());
                        }
                    })?;
                }
                out.sort();
                Ok(out)
            }
        }
    }

    /// The content hash of a graph file, or `None` when it's absent.
    pub fn file_digest(&self, path: &str) -> io::Result<Option<String>> {
        match self {
            Self::Checkout { top } => raw::file_digest(top, path),
            Self::Ref { mode } => raw::file_digest(mode.root(), path),
        }
    }

    /// The file's spelling as the graph holds it, matching in any case.
    pub fn disk_spelling(&self, path: &str) -> String {
        match self {
            Self::Checkout { top } => raw::disk_spelling(top, path),
            Self::Ref { .. } => self
                .files_under(path)
                .ok()
                .and_then(|f| {
                    f.into_iter()
                        .find(|f| Scope::new(f.as_str()) == Scope::new(path))
                })
                .unwrap_or_else(|| path.to_owned()),
        }
    }

    /// Whether `path` is in C and its cache file is as C has it.
    pub fn unchanged_since_head(&self, path: &str) -> io::Result<bool> {
        match self {
            Self::Checkout { top } => raw::unchanged_since_head(top, path),
            Self::Ref { mode } => {
                let repo = mdkg_git::source::SourceRepo::open(&mode.graph.common)?;
                let committed =
                    match repo.read_regular_file(&mode.commit(), path, cache::MAX_FILE_BYTES) {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) => return Ok(false),
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::FileTooLarge
                            ) =>
                        {
                            return Ok(false);
                        }
                        Err(error) => return Err(error),
                    };
                let file = mode.root().join(path);
                Ok(mdkg_git::read_capped(&file, committed.len() as u64 + 1)
                    .is_ok_and(|cached| cached == committed))
            }
        }
    }

    /// Every file under `path` at `rev` with its content hash.
    pub fn leaves(&self, rev: &str, path: &str) -> io::Result<BTreeMap<Scope, String>> {
        raw::leaves(self.repo(), rev, path)
    }

    pub fn leaves_read_only_cached(
        &self,
        rev: &str,
        path: &str,
        cache: Option<&Path>,
    ) -> io::Result<BTreeMap<Scope, String>> {
        raw::leaves_read_only_cached(self.repo(), rev, path, cache)
    }

    pub fn same_under(&self, a: &str, b: &str, path: &str) -> io::Result<bool> {
        raw::same_under(self.repo(), a, b, path)
    }

    pub fn touched_between(&self, base: &str, tip: &str, path: &str) -> io::Result<bool> {
        raw::touched_between(self.repo(), base, tip, path)
    }

    pub fn commit_of(&self, refname: &str) -> io::Result<String> {
        mdkg_git::commit_of(self.repo(), refname)
    }

    /// The graph content's commit: the checkout's HEAD, or C on the graph
    /// ref.
    pub fn head(&self) -> io::Result<Source> {
        match self {
            Self::Checkout { top } => raw::head(top),
            Self::Ref { mode } => Ok(Source {
                commit: mode.commit(),
                branch: mode.graph.name.clone(),
            }),
        }
    }

    /// The ref settlement observes: the graph ref, or main.
    pub fn settle_ref(&self) -> String {
        match self {
            Self::Checkout { top } => raw::main_ref(top),
            Self::Ref { mode } => mode.graph.name.clone(),
        }
    }

    fn repo(&self) -> &Path {
        match self {
            Self::Checkout { top } => top,
            Self::Ref { mode } => &mode.checkout,
        }
    }
}

/// Regular files under `rel` in `root`, repository-relative.
pub fn walk(root: &Path, rel: &str, found: &mut dyn FnMut(&str)) -> io::Result<()> {
    let dir = root.join(rel);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = format!("{rel}/{name}");
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(root, &child, found)?;
        } else if kind.is_file() {
            found(&child);
        }
    }
    Ok(())
}

/// `mdkg_coord_sqlite::git`, with the ref-mode guard: a call whose path
/// argument lies in a graph folder is refused (`graph.checkout_read`)
/// while ref mode is bound, since the checkout's copy (absent, or main's
/// stale one) is never the graph. Graph-file questions go through
/// [`GraphGit`] instead. Every other function forwards unchanged.
pub mod git {
    pub use mdkg_coord_sqlite::git::*;
    pub use mdkg_git::source::Transports;

    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::path::Path;

    use mdkg_coord::Scope;
    use mdkg_coord_sqlite::git as raw;

    /// Refuses `path` (repository-relative) when ref mode is bound and it
    /// names a graph folder or a file in one.
    pub fn guard(path: &str) -> io::Result<()> {
        let Some(mode) = super::bound() else {
            return Ok(());
        };
        let scope = Scope::new(path.trim_start_matches("./"));
        if !mode
            .paths
            .iter()
            .any(|p| Scope::new(p.as_str()).overlaps(&scope))
        {
            return Ok(());
        }
        let message = format!(
            "graph.checkout_read: {path} is a graph path, and ref mode never reads the \
             checkout's copy (use GraphGit)"
        );
        if cfg!(debug_assertions) {
            panic!("{message}");
        }
        Err(io::Error::other(message))
    }

    pub fn files_under(worktree: &Path, path: &str) -> io::Result<Vec<String>> {
        guard(path)?;
        raw::files_under(worktree, path)
    }

    pub fn file_digest(worktree: &Path, path: &str) -> io::Result<Option<String>> {
        guard(path)?;
        raw::file_digest(worktree, path)
    }

    pub fn disk_spelling(worktree: &Path, path: &str) -> String {
        if guard(path).is_err() {
            return path.to_owned();
        }
        raw::disk_spelling(worktree, path)
    }

    pub fn unchanged_since_head(worktree: &Path, path: &str) -> io::Result<bool> {
        guard(path)?;
        raw::unchanged_since_head(worktree, path)
    }

    pub fn same_under(repo: &Path, a: &str, b: &str, path: &str) -> io::Result<bool> {
        guard(path)?;
        raw::same_under(repo, a, b, path)
    }

    pub fn touched_between(repo: &Path, base: &str, tip: &str, path: &str) -> io::Result<bool> {
        guard(path)?;
        raw::touched_between(repo, base, tip, path)
    }

    pub fn leaves(repo: &Path, refname: &str, prefix: &str) -> io::Result<BTreeMap<Scope, String>> {
        guard(prefix)?;
        raw::leaves(repo, refname, prefix)
    }

    pub fn commit_paths(worktree: &Path, paths: &[String], message: &str) -> io::Result<bool> {
        for p in paths {
            guard(p)?;
        }
        raw::commit_paths(worktree, paths, message)
    }

    pub fn checkout_file(worktree: &Path, commit: &str, path: &str) -> io::Result<()> {
        guard(path)?;
        raw::checkout_file(worktree, commit, path)
    }

    pub fn changed_since(worktree: &Path, base: &str) -> io::Result<BTreeSet<String>> {
        if super::bound().is_some() {
            guard(".mdkg")?;
        }
        raw::changed_since(worktree, base)
    }
}

/// Publishes the binding the CLI's existing bind/replay path prepared.
pub fn set_bound(mode: Arc<RefMode>) {
    BOUND.with(|b| *b.borrow_mut() = Some(mode));
}

/// Where a hand edit was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandEdit {
    /// `checkout` (the invoking checkout differs from its own HEAD),
    /// `branch` (the branch has commits since the code base that touch a
    /// graph folder) or `rescued` (cache edits set aside).
    pub source: &'static str,
    /// A repository-relative path, a commit, or a rescued folder.
    pub at: String,
}

/// The one hint for a graph edit no mdkg write made, wherever it's
/// reported (`status`, `doctor`, a read that sets cache edits aside):
/// `folder` is where set-aside files are, when there's one.
pub fn hand_edit_hint(folder: Option<&Path>) -> String {
    edit_hint(folder, Rescue::HandEdit)
}

/// [`hand_edit_hint`] for files set aside as unclassified.
pub fn unclassified_hint(folder: &Path) -> String {
    edit_hint(Some(folder), Rescue::Unclassified)
}

/// What a folder under `<common>/mdkg/graph/rescued/` holds, by its
/// marker: the one classification `status` and `doctor` share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rescue {
    /// Cache edits no write made (no marker): a hand edit.
    HandEdit,
    /// Drift a write session didn't account for, or a marker that can't
    /// be read: listed, never importable.
    Unclassified,
    /// A write's own copies, kept after it stopped before publishing.
    Unfinished,
}

/// Every rescue folder with its kind, sorted.
pub fn rescued(common: &Path) -> Vec<(Rescue, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(common.join("mdkg/graph/rescued")) else {
        return Vec::new();
    };
    let mut out: Vec<(Rescue, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .map(|p| {
            let kind = match cache::kept(&p) {
                Ok(None) => Rescue::HandEdit,
                Ok(Some(k)) if k.kind == cache::KeptKind::Unfinished => Rescue::Unfinished,
                _ => Rescue::Unclassified,
            };
            (kind, p)
        })
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// The advice for one kind of rescue folder (or, with `HandEdit`, for a
/// checkout or branch edit too). A node's change is published only by
/// `node save`, so an edit goes only after it succeeds; each source goes its
/// own way, since deleting a tracked checkout file would be a new edit and a
/// branch commit isn't a file; an unfinished write is rerun, never saved by
/// hand, so its own steps (`done`'s settlement) run.
pub fn edit_hint(folder: Option<&Path>, kind: Rescue) -> String {
    let bin = mdkg_format::program::BIN;
    let at = folder.map_or_else(String::new, |f| {
        format!(
            "the files are at {}; ",
            crate::shown::shown_path(&f.display().to_string())
        )
    });
    let remove = "remove a rescue folder once nothing in it is wanted: status and doctor report \
                  it until it's gone";
    match kind {
        Rescue::HandEdit => format!(
            "{at}mdkg never reads them. To keep a node's change, run `{bin} node edit <id>`, \
             make it in that copy, then `{bin} node save <id>`. Only after the save succeeds, \
             clean up where the edit was: a rescued copy is deleted; a changed checkout file \
             is put back in both the index and the worktree with `git restore --staged \
             --worktree -- <path>` (an untracked one deleted); and a branch commit's graph \
             paths, and only those, are taken back to the code base in a new commit (`git \
             checkout <code base> -- <graph paths>`, or `git rm` for paths it added), so the \
             commit's other changes stay; status keeps listing that commit while it's on the \
             branch and not in the local code base: until a merge commit reaches the code base \
             here, and after a squash or rebase merge until the branch is rebased onto it. Keep any other rescued file: a later \
             release's importer publishes it, except in an `-unclassified-` folder, whose \
             files no importer takes (compare them with the graph). Then {remove}. `{bin} status --json` lists \
             every hand edit under graph.hand_edits"
        ),
        Rescue::Unclassified => format!(
            "{at}mdkg never reads them. These are unclassified, so no importer takes them: \
             compare them with the graph, and {remove}. `{bin} status --json` lists them under \
             graph.hand_edits"
        ),
        Rescue::Unfinished => format!(
            "{at}these are the copies of an mdkg write that stopped before it published (its \
             UNFINISHED.json names the op); mdkg never reads them. Run that command again \
             rather than saving its files by hand, so its own steps run; then {remove}"
        ),
    }
}

/// Every hand edit ref mode reports and never reads: `.mdkg/**` changes
/// in the invoking checkout against its own HEAD, the branch's commits
/// since the code base that touch a graph folder, and rescued cache
/// edits. Unfinished ops' kept copies aren't hand edits.
pub fn hand_edits(mode: &RefMode) -> Vec<HandEdit> {
    let mut out = Vec::new();
    match mdkg_git::hand_edits::checkout_paths(&mode.checkout, &mode.paths) {
        Ok(Some(paths)) => out.extend(paths.into_iter().map(|at| HandEdit {
            source: "checkout",
            at,
        })),
        Ok(None) | Err(_) => {
            let mut status = raw::command(&mode.checkout);
            status = status.args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--",
            ]);
            for p in &mode.paths {
                status = status.arg(format!(":(literal){p}"));
            }
            if let Ok(o) = status.run(None)
                && o.status.success()
            {
                for record in o.stdout.split(|b| *b == 0).filter(|r| r.len() > 3) {
                    out.push(HandEdit {
                        source: "checkout",
                        at: String::from_utf8_lossy(&record[3..]).into_owned(),
                    });
                }
            }
        }
    }
    if let Some(base) = &mode.graph.main_ref_base {
        let typed = (|| {
            let Some(base) = mdkg_git::rev_verify(&mode.checkout, &format!("{base}^{{commit}}"))?
            else {
                return Err(io::Error::other("the code base names no commit"));
            };
            let Some(head) = mdkg_git::rev_verify(&mode.checkout, "HEAD^{commit}")? else {
                return Err(io::Error::other("HEAD names no commit"));
            };
            mdkg_git::hand_edits::path_history(&mode.graph.common, &base, &head, &mode.paths, 20)
        })();
        match typed {
            Ok(Some(commits)) => out.extend(commits.into_iter().map(|at| HandEdit {
                source: "branch",
                at,
            })),
            Ok(None) | Err(_) => {
                let mut log = raw::command(&mode.checkout)
                    .args(["rev-list", "--max-count=20"])
                    .arg(format!("{base}..HEAD"))
                    .arg("--");
                for p in &mode.paths {
                    log = log.arg(format!(":(literal){p}"));
                }
                if let Ok(o) = log.run(None)
                    && o.status.success()
                {
                    for commit in String::from_utf8_lossy(&o.stdout).lines() {
                        out.push(HandEdit {
                            source: "branch",
                            at: commit.to_owned(),
                        });
                    }
                }
            }
        }
    }
    // An op's own unfinished copies aren't hand edits; files set aside
    // as unclassified, or a folder whose marker can't be read, are listed.
    out.extend(
        rescued(&mode.graph.common)
            .into_iter()
            .filter(|(kind, _)| *kind != Rescue::Unfinished)
            .map(|(_, f)| HandEdit {
                source: "rescued",
                at: f.display().to_string(),
            }),
    );
    out
}
