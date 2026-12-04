//! The repository context and lease target resolution, shared by every
//! lease caller. The CLI supplies its default actor and store TTL explicitly.

use super::claim::has_template_body;
use super::graph::{self as graph_git, GraphGit, RefMode, git};
use crate::place::{Place, RefPaths, STORE_SCOPE_PREFIX, is_store_scope};
use crate::store::{dangling, git_error, store_error};
use crate::view::is_role_or_turn;
use mdkg_coord::{Command, Mode, Scope, Status};
use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::resolve::{Resolution, resolve_error, resolve_qid};
use mdkg_graph::{GraphError, config, index};
use mdkg_index::resolve::{handle_error, resolve_noted};
use std::path::{Path, PathBuf};

/// The physical shared graph checkout's write gate. Ref mode writes the
/// graph ref instead; its bound cache is not a writable graph checkout.
pub fn require_writable(top: &Path, ref_mode: bool) -> Result<(), GraphError> {
    if ref_mode {
        return Ok(());
    }
    mdkg_session::install::worktree::ensure_graph_writable(top)
        .map_err(mdkg_session::RunError::into_graph_error)
}

/// The graph's place in its git repository.
#[derive(Debug)]
pub struct Repo {
    /// Where the graph is (root, top, prefix) and its lease keys.
    pub place: Place,
    /// The committed config [`Repo::committed_config`] reads, once
    /// per command (each read asks git for the repository's folders), and
    /// the agents committed beside it when a send asked first.
    pub committed: std::cell::OnceCell<(serde_json::Value, Option<crate::mail::CommittedAgents>)>,
    /// Ref mode: the graph is the graph ref, read from the cache (`root`),
    /// and `top` is the invoking checkout, for code paths and the store.
    pub mode: Option<std::sync::Arc<RefMode>>,
    /// The caller host's own node merge-driver command, never a request override.
    pub own_merge_driver: Option<String>,
}

impl std::ops::Deref for Repo {
    type Target = Place;

    fn deref(&self) -> &Place {
        &self.place
    }
}

/// Ref mode's paths, as a [`Place`] reads them.
fn ref_paths(mode: &RefMode) -> std::sync::Arc<RefPaths> {
    std::sync::Arc::new(RefPaths {
        root: mode.root().to_path_buf(),
        paths: mode.paths.clone(),
    })
}

/// Each graph root `Repo::open` checked in this process, by its canonical
/// path, with the worktree top and prefix the checks found and what they
/// saw on disk (#53). A command opens its repository several times; the
/// checks run on the first, and every git command after it names the
/// folders they found outright (git's own cache of checked worktrees). A
/// later open is served from here only while everything that decides which
/// repository the root belongs to is unchanged ([`Seen`]); anything else
/// runs every check again, which refreshes git's cache too. A root that
/// can't be canonicalized is always checked, and a failed check is never
/// kept.
static OPENED: std::sync::Mutex<Vec<(PathBuf, Opened)>> = std::sync::Mutex::new(Vec::new());

struct Opened {
    trust: mdkg_git::WorktreeTrust,
    top: PathBuf,
    prefix: String,
    /// The common git folder the check trusted, so a kept open notes its
    /// layout as a fresh one does ([`crate::git_env::note_repository`]).
    common: PathBuf,
    seen: Seen,
    at: std::time::Instant,
}

/// What [`Repo::check`] checked: the repository, its git folder and its
/// common git folder.
struct Checked {
    repo: Repo,
    git_dir: PathBuf,
    common: PathBuf,
}

/// How long a kept check serves: a command's opens, not a long-running
/// process's, which checks again as it did before #53. It also bounds what
/// the fingerprint can't see: the system config (root's to change).
const KEPT_FOR: std::time::Duration = std::time::Duration::from_secs(2);

/// The most of a config file read to look for includes.
const CONFIG_CAP: u64 = 1 << 20;

/// A file or folder as found: device and inode, and for a file its size
/// and change time, so the same name holding something else, or the same
/// file rewritten, differs. A folder's own size and times change whenever
/// an entry in it does, which says nothing about what it is.
type Stamp = (u64, u64, u64, i64, i64);

/// What decides which repository a graph root belongs to, as on disk: every
/// folder from the root up to `/` with its `.git` entry (or none), and,
/// for the nearest `.git`, the git and common folders it leads to and the
/// repository's config files (which name hooks).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    /// Each folder, root first.
    path: Vec<Step>,
    /// Where the nearest `.git` leads.
    repo: Option<Leads>,
}

/// A folder on the way up from the root, and its `.git` if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    dir: Stamp,
    git: Option<GitEntry>,
}

/// A `.git` entry: its stamp, and what a `.git` file says or a `.git` link
/// points at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GitEntry {
    stamp: Stamp,
    says: Option<String>,
}

/// The git folder and common folder a `.git` leads to (canonical, with
/// stamps), and the stamps of the repository's config files.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Leads {
    git_dir: PathBuf,
    git_dir_stamp: Stamp,
    common: PathBuf,
    common_stamp: Stamp,
    configs: Vec<Option<Stamp>>,
}

#[cfg(unix)]
fn stamp(meta: &std::fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    if meta.is_dir() {
        (meta.dev(), meta.ino(), 0, 0, 0)
    } else {
        (
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.ctime(),
            meta.ctime_nsec(),
        )
    }
}

/// What a `.git` entry says: a file's text, or a link's target.
fn says(entry: &Path, meta: &std::fs::Metadata) -> Option<String> {
    if meta.file_type().is_symlink() {
        std::fs::read_link(entry)
            .ok()
            .map(|t| t.display().to_string())
    } else if meta.is_file() {
        git::read_small(entry).ok()
    } else {
        None
    }
}

/// The git folder a `.git` entry leads to: the folder a `.git` folder or
/// link resolves to, or the one a `.git` file names.
fn leads_to(entry: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(entry).ok()?;
    if meta.is_file() {
        let text = git::read_small(entry).ok()?;
        let dir = text
            .trim_end_matches(['\n', '\r'])
            .strip_prefix("gitdir: ")?;
        std::fs::canonicalize(entry.parent()?.join(dir)).ok()
    } else {
        std::fs::canonicalize(entry).ok()
    }
}

#[cfg(unix)]
fn seen(root: &Path, config_files: Option<&[PathBuf]>) -> Option<Seen> {
    let mut path = Vec::new();
    let mut nearest = None;
    for dir in root.ancestors() {
        let entry = dir.join(".git");
        let git = match std::fs::symlink_metadata(&entry) {
            Ok(meta) => {
                nearest.get_or_insert_with(|| entry.clone());
                Some(GitEntry {
                    stamp: stamp(&meta),
                    says: says(&entry, &meta),
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        path.push(Step {
            dir: stamp(&std::fs::metadata(dir).ok()?),
            git,
        });
    }
    let repo = nearest.and_then(|entry| {
        let git_dir = leads_to(&entry)?;
        let common = match git::read_small(&git_dir.join("commondir")) {
            Ok(text) => {
                std::fs::canonicalize(git_dir.join(text.trim_end_matches(['\n', '\r']))).ok()?
            }
            Err(_) => git_dir.clone(),
        };
        let configs = config_stamps(&common, &git_dir, config_files)?;
        Some(Leads {
            git_dir_stamp: stamp(&std::fs::metadata(&git_dir).ok()?),
            common_stamp: stamp(&std::fs::metadata(&common).ok()?),
            git_dir,
            common,
            configs,
        })
    });
    Some(Seen { path, repo })
}

/// The config files git reads hooks from that a fingerprint can stamp: the
/// repository's, the worktree's, the user's, and the system's as
/// `$GIT_CONFIG_SYSTEM` names it (default `/etc/gitconfig`). `None` when
/// one includes another file (git would read that too), can't be read
/// whole, or a variable naming one is set but empty: then nothing is
/// kept, and every open checks. A git build's own defaults file (Apple's
/// `share/git-core/gitconfig`) belongs to whoever installed git, and
/// [`KEPT_FOR`] bounds it as git's hook discovery itself does between its
/// read and a later git command.
#[cfg(unix)]
fn config_stamps(
    common: &Path,
    git_dir: &Path,
    config_files: Option<&[PathBuf]>,
) -> Option<Vec<Option<Stamp>>> {
    use std::os::unix::fs::FileTypeExt;
    let mut files = vec![common.join("config"), git_dir.join("config.worktree")];
    files.extend_from_slice(config_files?);
    files
        .iter()
        .map(|file| match std::fs::metadata(file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
            Err(_) => None,
            // `/dev/null` (as `GIT_CONFIG_GLOBAL` often is) reads as
            // empty; its times change with every write to it, so it's
            // stamped by identity only.
            Ok(meta) if meta.file_type().is_char_device() => {
                use std::os::unix::fs::MetadataExt;
                Some(Some((meta.dev(), meta.ino(), 0, 0, 0)))
            }
            Ok(meta) => {
                let text = git::read_capped(file, CONFIG_CAP + 1).ok()?;
                let includes = String::from_utf8_lossy(&text)
                    .to_ascii_lowercase()
                    .contains("include");
                (text.len() as u64 <= CONFIG_CAP && !includes).then(|| Some(stamp(&meta)))
            }
        })
        .collect()
}

/// Without inodes nothing can tell a folder replaced at the same path, so
/// nothing is kept: every open checks.
#[cfg(not(unix))]
fn seen(_root: &Path, _config_files: Option<&[PathBuf]>) -> Option<Seen> {
    None
}

impl AsRef<Repo> for Repo {
    fn as_ref(&self) -> &Repo {
        self
    }
}

impl Repo {
    /// Opens with the caller's Git config-file inputs; unknown inputs disable caching.
    pub fn open(
        root: &Path,
        config_files: Option<&[PathBuf]>,
        own_merge_driver: Option<String>,
    ) -> Result<Self, GraphError> {
        let mut repo = Self::open_context(root, config_files)?;
        repo.own_merge_driver = own_merge_driver;
        Ok(repo)
    }

    /// The repository the call's graph files are in. A graph-ref graph's
    /// files are its cache, which is no worktree: its repository is the
    /// ref context the call's interface bound with them (the CLI's binding
    /// or [`crate::Graph::bind_current_files`], either way on the graph),
    /// with no git process. Anything else opens at the files (REFMODEREAD:
    /// a linked kernel bound only the graph, so the cache was opened as a
    /// worktree and git refused it).
    pub(crate) fn of_call(call: &crate::Call) -> Result<Self, GraphError> {
        let files = call.files()?;
        let bound = call
            .graph()?
            .ref_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match bound {
            Some(mode) => Ok(Self::from_ref_mode(mode, None)),
            None => Self::open(files, None, None),
        }
    }

    /// Read committed graph authority from the checked call's repository
    /// coordinates, with no cache binding or worktree changes.
    pub(crate) fn for_committed_read(call: &crate::Call) -> Result<Self, GraphError> {
        let graph = call.graph()?;
        let prefix = graph.root.strip_prefix(&graph.top).map_err(|_| {
            GraphError::failure(Code::EntryGit, "the graph root is outside its git checkout")
        })?;
        let prefix = if prefix.as_os_str().is_empty() {
            String::new()
        } else {
            format!("{}/", prefix.to_string_lossy().replace('\\', "/"))
        };
        Ok(Self {
            place: Place::new(graph.root.clone(), graph.top.clone(), prefix, None),
            committed: std::cell::OnceCell::new(),
            mode: None,
            own_merge_driver: None,
        })
    }

    /// A repository on the common binder's already-resolved ref context.
    pub fn from_ref_mode(mode: std::sync::Arc<RefMode>, own_merge_driver: Option<String>) -> Self {
        Self {
            place: Place::new(
                mode.root().to_path_buf(),
                mode.checkout.clone(),
                String::new(),
                Some(ref_paths(&mode)),
            ),
            committed: std::cell::OnceCell::new(),
            mode: Some(mode),
            own_merge_driver,
        }
    }

    fn open_context(root: &Path, config_files: Option<&[PathBuf]>) -> Result<Self, GraphError> {
        // Ref mode: the root `bind` handed the command is the cache, which
        // no git check applies to; its checkout was checked when bound.
        if let Some(mode) = graph_git::for_root(root) {
            crate::git_env::note_repository(&mode.graph.common);
            return Ok(Self::from_ref_mode(mode, None));
        }
        let trust = mdkg_git::WorktreeTrust::current();
        let Ok(canonical) = std::fs::canonicalize(root) else {
            return Ok(Self::check(root)?.repo);
        };
        let before = seen(&canonical, config_files);
        let kept = OPENED.lock().ok().and_then(|opened| {
            opened
                .iter()
                .find(|(r, o)| {
                    *r == canonical
                        && o.trust == trust
                        && o.at.elapsed() < KEPT_FOR
                        && before.as_ref() == Some(&o.seen)
                })
                .map(|(_, o)| (o.top.clone(), o.prefix.clone(), o.common.clone()))
        });
        if let Some((top, prefix, common)) = kept {
            crate::git_env::note_repository(&common);
            return Ok(Self {
                place: Place::new(root.to_path_buf(), top, prefix, None),
                committed: std::cell::OnceCell::new(),
                mode: None,
                own_merge_driver: None,
            });
        }
        let Checked {
            repo,
            git_dir,
            common,
        } = Self::check(root)?;
        // Kept only if nothing changed while the checks ran, and the nearest
        // `.git` leads to the git folder they trusted: so what's kept is
        // what was checked.
        let after = seen(&canonical, config_files);
        let checked = after
            .as_ref()
            .and_then(|s| s.repo.as_ref())
            .is_some_and(|leads| leads.git_dir == git_dir);
        if let (true, Some(seen), Ok(mut opened)) =
            (checked && before == after, after, OPENED.lock())
        {
            opened.retain(|(r, _)| *r != canonical);
            opened.push((
                canonical,
                Opened {
                    trust,
                    top: repo.top.clone(),
                    prefix: repo.prefix.clone(),
                    common,
                    seen,
                    at: std::time::Instant::now(),
                },
            ));
        }
        Ok(repo)
    }

    /// Every check `open` makes, run now, and the git folders they trusted.
    fn check(root: &Path) -> Result<Checked, GraphError> {
        let discovered = crate::git_env::naming(
            crate::git_env::GitLayout::Discovery,
            "the checkout's discovery",
            || git::toplevel(root),
        );
        let top = discovered.map_err(|e| {
            git_error(e).with_hint("coordination needs the graph to be inside a git repository")
        })?;
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        // Git skips a `.git` it can't use and finds a repository further
        // up: every command refuses when the skipped one may hold this
        // graph's store, so nothing is granted in the wrong repository.
        let top_canonical = std::fs::canonicalize(&top).unwrap_or_else(|_| top.clone());
        if let Some(entry) = skipped_store(&canonical, &top_canonical) {
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!(
                    "git skipped {}, which may hold this graph's coordinator store",
                    entry.display()
                ),
            )
            .with_hint(if dangling(&entry) {
                format!(
                    "{} links to {}, which is gone (a disk that isn't mounted?): restore the target",
                    entry.display(),
                    std::fs::read_link(&entry)
                        .map(|t| t.display().to_string())
                        .unwrap_or_default()
                )
            } else {
                format!(
                    "git can't use {} (its HEAD, objects or refs are missing, or it can't be \
                     read): restore it or fix its permissions; remove it only if it holds no \
                     mdkg/coord.sqlite",
                    entry.display()
                )
            }));
        }
        // Checked once, then named outright to every git command, so an
        // agent can't swap where `.git` leads in between. A refusal is a
        // store failure: nobody may act or read leases as if none were held.
        let checkout = git::check_worktree(root).map_err(|e| {
            let message = e.to_string();
            let hint = if message.contains("this Git has no --attr-source") {
                git::upgrade_hint()
            } else {
                "the worktree's .git must link to its repository's git folder (see `git worktree repair`)"
                    .to_string()
            };
            GraphError::failure(
                Code::CoordStoreFailed,
                format!("won't trust this worktree's git link: {message}"),
            )
            .with_hint(hint)
        })?;
        // The top every later git command uses is the one checked, never
        // the earlier unchecked reading (a `.git` swapped in between).
        if checkout.top != top_canonical {
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!(
                    "won't trust this worktree's git link: git placed it at {} and then at {}",
                    top_canonical.display(),
                    checkout.top.display()
                ),
            )
            .with_hint("is something rewriting .git? Run the command again"));
        }
        crate::git_env::note_repository(&checkout.common);
        let git_dir = checkout.git_dir;
        let top = checkout.top;
        let prefix = canonical
            .strip_prefix(&top)
            .map(|p| {
                let s = p.to_string_lossy().replace('\\', "/");
                if s.is_empty() { s } else { format!("{s}/") }
            })
            .unwrap_or_default();
        Ok(Checked {
            repo: Self {
                place: Place::new(root.to_path_buf(), top, prefix, None),
                committed: std::cell::OnceCell::new(),
                mode: None,
                own_merge_driver: None,
            },
            git_dir,
            common: checkout.common,
        })
    }

    /// How a command names `scope` from this graph: its path relative to the
    /// graph root, or a role or turn as it is.
    /// Spelled so it resolves back to exactly `scope`, relative to the graph
    /// root: `./<rest>` inside it (never a bare word, which could read as a
    /// node id or a role), `.` for the root itself, `../…` outside it (no
    /// machine-specific absolute path in a hint).
    pub fn target_of(&self, scope: &Scope) -> String {
        let s = scope.as_str();
        if is_named_scope(scope) {
            return s.to_string();
        }
        let root = self.prefix.trim_end_matches('/');
        let depth = if root.is_empty() {
            0
        } else {
            root.split('/').count()
        };
        let inside = root.is_empty() || Scope::new(root).contains(scope);
        if !inside {
            // Up to the folders the root and the scope share, then down.
            let ups: Vec<&str> = root.split('/').collect();
            let downs: Vec<&str> = s.split('/').filter(|x| !x.is_empty()).collect();
            let shared = ups
                .iter()
                .zip(&downs)
                .take_while(|(a, b)| Scope::new(**a) == Scope::new(**b))
                .count();
            let mut parts: Vec<&str> = vec![".."; ups.len() - shared];
            parts.extend(&downs[shared..]);
            return parts.join("/");
        }
        let rest: Vec<&str> = s.split('/').skip(depth).collect();
        if rest.is_empty() || rest.iter().all(|r| r.is_empty()) {
            ".".to_string()
        } else {
            format!("./{}", rest.join("/"))
        }
    }

    /// A node's scope for a lease or a record: refused when its first
    /// segment starts like a role or a turn (a graph or workspace in a
    /// folder named `run:x`), whose leases would overlap the named one.
    pub fn leaf(&self, graph_path: &str) -> Result<Scope, GraphError> {
        if let Some(scope) = self.store_scope(graph_path) {
            if scope.as_str() == STORE_SCOPE_PREFIX {
                return Err(GraphError::failure(
                    Code::NodeBadId,
                    format!("{graph_path} names no node id, so it can't be leased"),
                )
                .with_hint("give the file an `id:`, or remove it from the store's work folder"));
            }
            return Ok(scope);
        }
        let scope = self.scope_for(graph_path);
        if aliases_named(scope.as_str()) {
            return Err(named_folder(scope.as_str()));
        }
        Ok(scope)
    }

    /// Whether `scope` is a whole graph: this graph's `.mdkg` folder or any
    /// folder holding it, or any `.mdkg` folder (another graph's, or a
    /// workspace's): one lease on it would block everyone.
    pub fn whole_graph(&self, scope: &Scope) -> bool {
        scope.as_str().is_empty()
            || scope.contains(&self.graph_scope())
            || scope
                .as_str()
                .rsplit('/')
                .next()
                .is_some_and(|p| p.eq_ignore_ascii_case(".mdkg"))
    }

    /// Whether a lease on `target` would hold node folders wholesale: a
    /// folder (or a path that may become one) that is, holds or sits in
    /// any `.mdkg` folder or a workspace's node folder. A file inside one
    /// (a node, the config) is fine. Checked on the scope granted, after
    /// links resolve, so a target flipped to a link between a caller's
    /// check and this one is caught.
    pub fn node_folder_lease(&self, target: &Target) -> Result<bool, GraphError> {
        // A role or a turn is a name, never a folder.
        if is_named_scope(&target.scope) {
            return Ok(false);
        }
        let s = target.scope.as_str().to_lowercase();
        // As the disk spells it: scopes ignore case, a case-sensitive disk
        // doesn't.
        let spelled = self.on_disk(target.scope.as_str());
        let on_disk = self.disk_base(&spelled).join(&spelled);
        // Node folders of this graph and of every graph above the scope.
        let mut folders: Vec<Scope> = self.node_folders().1.clone();
        let parts: Vec<&str> = spelled.split('/').collect();
        for i in 0..parts.len() {
            let dir = parts[..i].join("/");
            if self
                .disk_base(&dir)
                .join(&dir)
                .join(config::CONFIG_PATH)
                .is_file()
            {
                folders.extend(self.nested(&dir).node_folders().1.iter().cloned());
            }
        }
        // Never a scope that is or holds a node folder, whatever it looks
        // like or whether it exists yet, including dotted folder names
        // such as `w/docs.v1`.
        if s.rsplit('/').next() == Some(".mdkg") || folders.iter().any(|f| target.scope.contains(f))
        {
            return Ok(true);
        }
        // A path that doesn't exist yet is a file unless it was named as a
        // folder (a trailing `/`); inside a node folder, a dotless name is
        // a folder too (`work`, `design`), and a dotfile or a dotted name a
        // file (`.gitignore`, a node).
        let inside =
            s.split('/').any(|p| p == ".mdkg") || folders.iter().any(|f| f.contains(&target.scope));
        let last = s.rsplit('/').next().unwrap_or(&s);
        let missing_file = !inside || last.ends_with(".md") || last.starts_with('.');
        let file = !target.folder && (on_disk.is_file() || (!on_disk.exists() && missing_file));
        if file {
            return Ok(false);
        }
        // A folder inside a node folder.
        if inside {
            return Ok(true);
        }
        // A graph below it, anywhere: its node folders are inside.
        if on_disk.join(config::CONFIG_PATH).is_file() {
            return Ok(true);
        }
        if self.mode.as_ref().is_some_and(|m| m.holds(&spelled)) {
            let files = self.graph_git().files_under(&spelled).map_err(git_error)?;
            return Ok(files.iter().any(|f| is_graph_config(f)));
        }
        // In process, once per folder for a run of checks (the stop audit's;
        // 1a04 review V2 F18), under the run's budget. In a run, a read the
        // in-process listing can't finish is the run's refusal, never git
        // (V3 F18); outside one, git answers it, as before.
        // Each folder's answer, an error or refusal included, is read once
        // a run, and after a refusal nothing more is read (V5 F26).
        if let Some(answer) = folder_memo::get(&self.top, &spelled) {
            return answer;
        }
        let run = folder_memo::budget();
        let budget = run.unwrap_or(mdkg_git::Budget::DEFAULT);
        let answer = match folder_listing(&self.top, &spelled, &budget) {
            Ok((listed, left)) => {
                // The run's next read gets only what this one left
                // (codex-5 V4 #1), a listing error's read too (V5 F26).
                folder_memo::spent(left);
                listed
                    .map(|names| names.iter().any(|f| is_graph_config(f)))
                    .map_err(|listing| git_error(std::io::Error::other(listing)))
            }
            Err(refused) if run.is_some() => {
                let why = refused.to_string();
                folder_memo::refuse(refused, GraphError::failure(Code::IoGitFailed, why.clone()));
                Err(GraphError::failure(Code::IoGitFailed, why))
            }
            Err(_) => git::files_under(&self.top, &spelled)
                .map(|files| files.iter().any(|f| is_graph_config(f)))
                .map_err(git_error),
        };
        folder_memo::put(&self.top, &spelled, answer.clone());
        answer
    }
}

/// Whether `f`, a path relative to the top, is a graph's config file.
fn is_graph_config(f: &str) -> bool {
    let f = f.to_lowercase();
    f == config::CONFIG_PATH || f.ends_with(&format!("/{}", config::CONFIG_PATH))
}

/// The files inside the folder `spelled` (relative to the checkout `top`)
/// that `git ls-files --cached --others --exclude-standard` lists, read in
/// process under `budget` with no process started, and what is left of
/// `budget` after it: the index's paths, the untracked files no rule
/// ignores, and each nested repository as its folder with a trailing `/`,
/// as git lists one (codex-5 V4 #2). As that listing (the coordinator's
/// `files_in`) refuses, so does this: two names in the folder that differ
/// only in case, a case-only rename staged (V3 F23), or a name that isn't
/// UTF-8, each the inner error's text. A layout or a limit the in-process
/// reads don't answer is the outer refusal.
pub(crate) fn folder_listing(
    top: &Path,
    spelled: &str,
    budget: &mdkg_git::Budget,
) -> Result<(Result<Vec<String>, String>, mdkg_git::Budget), mdkg_git::Refusal> {
    use mdkg_git::walk::Class;
    use mdkg_git::{Conversion, Layout, Place, Refusal};
    let folder = Scope::new(spelled);
    let unplaced = || Refusal::Unanswered {
        layout: Layout::Discovery,
        at: PathBuf::new(),
    };
    #[cfg(test)]
    FOLDER_READS.with(|n| n.set(n.get() + 1));
    let read = mdkg_git::children::without_spawn(|| -> Result<_, Refusal> {
        let checkout = mdkg_git::checked_worktree(top).map_err(|_| unplaced())?;
        let place = |rel: &Path| match rel.to_str().map(Scope::new) {
            Some(here) if folder.contains(&here) => Place::Under,
            Some(here) if here.contains(&folder) => Place::Above,
            // A name that isn't UTF-8 is read, so it can be refused.
            None => Place::Under,
            Some(_) => Place::Outside,
        };
        // One read, tracked and walked, under one budget.
        mdkg_git::walk::changes_left(
            &checkout,
            Conversion::Changed,
            &[Class::Untracked, Class::Nested],
            &place,
            budget,
        )
    });
    let (found, left) = read.map_err(|_| unplaced())??;
    let tracked = &found.tracked;
    let nested: Vec<PathBuf> = found
        .nested
        .iter()
        .map(|p| {
            let mut listed = p.as_os_str().to_owned();
            listed.push("/");
            PathBuf::from(listed)
        })
        .collect();
    let index: std::collections::HashSet<&PathBuf> = tracked.cached.iter().collect();
    let mut present: Vec<&PathBuf> = found
        .untracked
        .iter()
        .chain(&nested)
        .chain(&tracked.cached)
        .collect();
    present.sort();
    present.dedup();
    let deleted: Vec<&PathBuf> = tracked.head.iter().filter(|p| !index.contains(p)).collect();
    Ok((case_checked(&folder, &present, &deleted), left))
}

#[cfg(test)]
thread_local! {
    /// The folder listings this thread has read.
    pub(crate) static FOLDER_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `present` and `deleted` (paths relative to the top) inside `folder`,
/// refused as the coordinator's listing refuses them: a name that isn't
/// UTF-8, two present names that differ only in case, and a deleted name
/// that differs only in case from a present one (a case-only rename
/// staged). The present names, each once.
fn case_checked(
    folder: &Scope,
    present: &[&PathBuf],
    deleted: &[&PathBuf],
) -> Result<Vec<String>, String> {
    let mut seen: std::collections::BTreeMap<Scope, String> = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for (names, gone) in [(present, false), (deleted, true)] {
        for name in names {
            let Some(f) = name.to_str() else {
                let lossy = name.to_string_lossy();
                if folder.contains(&Scope::new(lossy.as_ref())) {
                    return Err(format!(
                        "{lossy} has a name that isn't UTF-8, which mdkg can't name to git; rename it"
                    ));
                }
                continue;
            };
            let leaf = Scope::new(f);
            if !folder.contains(&leaf) {
                continue;
            }
            match seen.get(&leaf) {
                Some(other) if other == f => {}
                Some(other) if gone => {
                    return Err(format!(
                        "a rename of {f} to {other}, differing only in case, is staged; \
                         commit it with `git commit` first, then try again"
                    ));
                }
                Some(other) => {
                    return Err(format!(
                        "{other} and {f} differ only in case; mdkg treats them as one file, \
                         so rename one with `git mv`"
                    ));
                }
                None => {
                    seen.insert(leaf, f.to_owned());
                    if !gone {
                        out.push(f.to_owned());
                    }
                }
            }
        }
    }
    Ok(out)
}

/// The answers [`Repo::node_folder_lease`]'s folder listing gave during a
/// run of lease checks ([`folder_memo::run`]), by top and folder: outside
/// one, nothing is kept.
pub(crate) mod folder_memo {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use mdkg_graph::GraphError;

    type Answer = Result<bool, GraphError>;

    /// One run: its answers by top and folder, its budget, and the first
    /// read it couldn't finish, with the error every later check gives.
    struct Run {
        answers: HashMap<(PathBuf, String), Answer>,
        budget: mdkg_git::Budget,
        refused: Option<(mdkg_git::Refusal, GraphError)>,
    }

    thread_local! {
        static RUN: std::cell::RefCell<Option<Run>> = const { std::cell::RefCell::new(None) };
    }

    /// `f`, its checks of one folder answered once, all drawing on the one
    /// `budget` (each read gets what the reads before it left), and the
    /// first folder read it couldn't finish in process. Nested runs share
    /// the outer one; an unwind ends the run.
    pub(crate) fn run<T>(
        budget: mdkg_git::Budget,
        f: impl FnOnce() -> T,
    ) -> (T, Option<mdkg_git::Refusal>) {
        struct End(bool);
        impl Drop for End {
            fn drop(&mut self) {
                if self.0 {
                    RUN.with(|r| *r.borrow_mut() = None);
                }
            }
        }
        let started = RUN.with(|r| {
            let mut r = r.borrow_mut();
            if r.is_some() {
                return false;
            }
            *r = Some(Run {
                answers: HashMap::new(),
                budget,
                refused: None,
            });
            true
        });
        let end = End(started);
        let answer = f();
        let refused = if end.0 {
            RUN.with(|r| {
                r.borrow_mut()
                    .as_mut()
                    .and_then(|run| run.refused.take())
                    .map(|(refused, _)| refused)
            })
        } else {
            None
        };
        (answer, refused)
    }

    /// The run's budget: `None` outside a run.
    pub(super) fn budget() -> Option<mdkg_git::Budget> {
        RUN.with(|r| r.borrow().as_ref().map(|run| run.budget))
    }

    /// What the run's last folder read left of its budget, for the next.
    pub(super) fn spent(left: mdkg_git::Budget) {
        RUN.with(|r| {
            if let Some(run) = r.borrow_mut().as_mut() {
                run.budget = left;
            }
        });
    }

    /// A folder read the run couldn't finish, and the error it gave: the
    /// first is kept, and every later check in the run gives its error
    /// without reading (V5 F26).
    pub(super) fn refuse(refused: mdkg_git::Refusal, error: GraphError) {
        RUN.with(|r| {
            if let Some(run) = r.borrow_mut().as_mut() {
                run.refused.get_or_insert((refused, error));
            }
        });
    }

    /// The run's answer for `folder`: the refusal's error once one is
    /// recorded, else the folder's own answer, if read.
    pub(super) fn get(top: &Path, folder: &str) -> Option<Answer> {
        RUN.with(|r| {
            let r = r.borrow();
            let run = r.as_ref()?;
            if let Some((_, error)) = &run.refused {
                return Some(Err(error.clone()));
            }
            run.answers
                .get(&(top.to_path_buf(), folder.to_owned()))
                .cloned()
        })
    }

    pub(super) fn put(top: &Path, folder: &str, answer: Answer) {
        RUN.with(|r| {
            if let Some(run) = r.borrow_mut().as_mut() {
                run.answers
                    .insert((top.to_path_buf(), folder.to_owned()), answer);
            }
        });
    }
}

impl Repo {
    /// Whether a claim of `scope` would still be granted by this build's
    /// rules on text, whole graphs and node folders: `renew` lets a lease
    /// an older build granted otherwise lapse.
    pub fn lease_still_granted(&self, scope: &Scope) -> bool {
        if is_named_scope(scope) {
            return true;
        }
        let target = Target {
            scope: scope.clone(),
            label: String::new(),
            missing: false,
            folder: {
                let spelled = self.on_disk(scope.as_str());
                self.disk_base(&spelled).join(&spelled).is_dir()
            },
            node: None,
            qid: None,
            node_key: None,
            template_body: false,
        };
        check_scope_text(scope).is_ok()
            && !self.whole_graph(scope)
            // A listing that fails says nothing about the lease: kept.
            && !self.node_folder_lease(&target).unwrap_or(false)
    }

    /// The seam every graph-file git question goes through: the cache and
    /// its commit in ref mode, the checkout and its HEAD otherwise.
    pub fn graph_git(&self) -> GraphGit<'_> {
        match &self.mode {
            Some(mode) => GraphGit::Ref { mode },
            None => GraphGit::Checkout { top: &self.top },
        }
    }

    pub fn store_with_ttl(&self, ttl: u64) -> Result<Store, GraphError> {
        Ok(self.configure_store(crate::store::open_for(&self.top, ttl)?))
    }

    /// Applies the same committed mail-grace setting to a writable or guarded reader.
    pub fn configure_store(&self, mut store: Store) -> Store {
        // Acked mail stays readable for the configured grace whatever
        // command acks it (friction item 72). The mail commands that ack or
        // send refuse a bad value; elsewhere it falls back to the default.
        store.set_ack_grace_days(
            self.committed_config()
                .and_then(|config| crate::mail::ack_grace_days(&config))
                .unwrap_or(crate::mail::DEFAULT_ACK_GRACE_DAYS),
        );
        store
    }

    /// Brings the coordinator up to date before a command acts on it:
    /// applies what main holds, so settlement is current, then expires leases
    /// past their deadline, so a lease that ran out never blocks a claim, a
    /// `done` or its owner's fresh claim.
    /// `now` is the command's one clock reading, so a lease judged live here
    /// is still live when the command acts.
    pub fn observe(&self, store: &mut Store, now: u64) -> Result<(), GraphError> {
        self.observe_main(store)?;
        self.expire_due(store, now)
    }

    /// Expires leases past their deadline: all a role or a turn needs,
    /// since neither depends on main.
    pub fn expire_due(&self, store: &mut Store, now: u64) -> Result<(), GraphError> {
        expire_due(store, now)
    }

    fn observe_main(&self, store: &mut Store) -> Result<(), GraphError> {
        let Some(main) = self.observation_ref()? else {
            return Ok(());
        };
        store
            .observe_main(&self.top, &main, &self.graph_scope().to_string())
            .map(drop)
            .map_err(store_error)
    }

    /// The ref both writers and status observe. Resolving it runs no store IO.
    pub fn observation_ref(&self) -> Result<Option<String>, GraphError> {
        // Ref mode: the graph ref wins (G5). It was checked when bound.
        if let Some(mode) = &self.mode {
            return Ok(Some(mode.graph.name.clone()));
        }
        let main = git::main_ref(&self.top);
        // A repository with no commit yet: main is unborn and holds
        // nothing, so there's nothing to observe, and work goes on before
        // the first commit. A missing main beside other branches is still
        // a misnamed one.
        if !git::has_ref(&self.top, &main) && mdkg_git::no_commits(&self.top).map_err(git_error)? {
            return Ok(None);
        }
        if !git::has_ref(&self.top, &main) {
            return Err(GraphError::failure(
                Code::IoGitFailed,
                format!("main branch {main} not found"),
            )
            .with_hint("set it with `git config mdkg.mainRef <branch>` (or $MDKG_MAIN_REF)"));
        }
        Ok(Some(main))
    }

    /// The actor a worktree names by default, its folder's name, with no
    /// look at `$MDKG_ACTOR` (a Codex hook in a shared daemon).
    pub fn folder_actor(&self) -> String {
        self.top
            .file_name()
            .map_or("agent".into(), |n| n.to_string_lossy().into_owned())
    }

    /// Where a command must run to act on this repository's graph and
    /// store, as a `--read-only` refusal names it: the graph root in
    /// checkout mode, which may be a folder inside the git checkout, and
    /// the checkout in ref mode, whose root is the ref's cache (#17326).
    pub fn command_root(&self) -> &Path {
        if self.mode.is_some() {
            &self.top
        } else {
            &self.root
        }
    }

    pub fn actor(&self, flag: Option<String>) -> String {
        flag.filter(|a| !a.trim().is_empty()).unwrap_or_else(|| {
            self.top
                .file_name()
                .map_or("agent".into(), |n| n.to_string_lossy().into_owned())
        })
    }

    /// A node id, or a file or folder path, as a scope and a label for
    /// messages.
    pub fn resolve(&self, target: &str) -> Result<Target, GraphError> {
        // Refusals below may quote the target: never hidden characters.
        refuse_hidden(target)?;
        if is_path_argument(target) {
            return self.path_target(target);
        }
        // Named scopes (M1), held as leases on their own names: a role
        // mailbox (`role:<name>`), and an agent's turn the launcher holds
        // (`run:<name>`, no mailbox). Names are lowercase and may contain
        // `:` (`run:codex:pr19`); any other case is refused, so no
        // spelling can squat on one.
        for kind in ["role", "run"] {
            let prefix = format!("{kind}:");
            if !target
                .get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(&prefix))
            {
                continue;
            }
            let name = target.get(prefix.len()..).unwrap_or_default();
            let noun = if kind == "run" { "turn" } else { "role" };
            if !target.starts_with(&prefix) || !crate::actor::is_lower_name(name) {
                return Err(GraphError::usage(
                    Code::MsgBadId,
                    format!(
                        "a {noun} is `{kind}:<name>`, lowercase a-z, 0-9, `.`, `_`, `-` and `:`"
                    ),
                ));
            }
            return Ok(Target {
                scope: Scope::new(target),
                label: target.to_string(),
                missing: false,
                folder: false,
                node: None,
                qid: None,
                node_key: None,
                template_body: false,
            });
        }
        let config = config::load(&self.root)?;
        // A graph that can't be indexed still leases plain paths; a node
        // file among them is refused later, where its key is read.
        let looks_like_path = self.root.join(target).exists()
            || self
                .in_other_worktree(&format!("{}{target}", self.prefix))
                .is_some();
        let index = match index::build(&self.root, &config) {
            Ok(index) => index,
            Err(_) if looks_like_path && !target.starts_with("mdkg://") => {
                return self.path_target(target);
            }
            Err(e) => return Err(e),
        };
        match resolve_qid(&index, target, None) {
            Resolution::Ok(qid) => self.node_target(&index, &qid),
            // Not a node: a path, if it looks like one or names a file or
            // folder in any worktree of the repository (so `claim README.md`
            // works). Identity
            // refs and ambiguous ids are never paths.
            Resolution::Missing(_) if !target.starts_with("mdkg://") && looks_like_path => {
                self.path_target(target)
            }
            other => Err(resolve_error("id", target, &other, None)),
        }
    }

    /// A node's lease target, by qid.
    fn node_target(&self, index: &mdkg_graph::Index, qid: &str) -> Result<Target, GraphError> {
        // One wording for a handle nothing matches (the audit's E2).
        let node = index.get(qid).ok_or_else(no_node_matches)?;
        let scope = self.leaf(&node.path)?;
        let node_key = Some(self.node_key(&scope, qid));
        Ok(Target {
            scope,
            label: crate::records::display_ref(qid),
            missing: false,
            folder: false,
            node: Some(node.status.as_deref() == Some("done")),
            node_key,
            qid: Some(qid.to_string()),
            template_body: has_template_body(&node.body),
        })
    }

    /// [`Repo::resolve`] for what a person or agent typed to name a node
    /// (`claim`, `sync`), with every kind of handle:
    /// - a target containing `/` is only a path (except an identity ref);
    /// - a bare name of an existing path is that path, with a note when
    ///   it also names a node;
    /// - otherwise a full id, an exact legacy id, a unique id prefix, or a
    ///   title fragment matching exactly one node (several refuse, exit 7,
    ///   listing them);
    /// - any handle that isn't the node's full id is named in a
    ///   `node.resolved` note (id and title), so the actor sees what was
    ///   claimed.
    pub fn resolve_handle_target(
        &self,
        target: &str,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Target, GraphError> {
        self.resolve_handle(target, false, notices)
    }

    /// [`Repo::resolve_handle_target`] for a claim: a name that's no node
    /// and no path in any worktree (and has no `/` to read as one) is
    /// refused as a missing path, whose hint names `--new` and a trailing
    /// `/`, since the claimer most likely means a path it's about to
    /// create.
    pub fn resolve_claim_target(
        &self,
        target: &str,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Target, GraphError> {
        self.resolve_handle(target, true, notices)
    }

    fn resolve_handle(
        &self,
        target: &str,
        claim: bool,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Target, GraphError> {
        refuse_hidden(target)?;
        if is_path_argument(target) {
            return self.path_target(target);
        }
        let named = ["role:", "run:"].iter().any(|p| {
            target
                .get(..p.len())
                .is_some_and(|t| t.eq_ignore_ascii_case(p))
        });
        if named || target.starts_with("mdkg://") {
            return self.resolve(target);
        }
        // Repository-relative, read where it lives: in ref mode the root
        // is the graph cache, and a code file is in the checkout.
        let rel = format!("{}{target}", self.prefix);
        let exists =
            self.disk_base(&rel).join(&rel).exists() || self.in_other_worktree(&rel).is_some();
        let config = config::load(&self.root)?;
        let index = match index::build(&self.root, &config) {
            Ok(index) => index,
            // As `resolve`: a graph that can't be indexed still leases
            // plain paths.
            Err(_) if exists => return self.path_target(target),
            Err(e) => return Err(e),
        };
        let (resolved, notes) = resolve_noted(&index, target, None);
        if exists {
            if let Resolution::Ok(qid) = &resolved {
                let title = index.get(qid).map_or("", |n| n.title.as_str());
                let id = mdkg_index::resolve::display_id(&index, qid);
                // A 0.7 id is unmistakable, so a title that also matches
                // is only worth a note (a fresh agent found a warning
                // alarming); a 0.6 graph's short ids keep the warning.
                let severity = if index.graph_id.is_some() {
                    Severity::Info
                } else {
                    Severity::Warning
                };
                notices.push(
                    Diagnostic::new(
                        Code::NodeAmbiguous,
                        severity,
                        format!(
                            "the target names an existing path, so the path is leased; it also \
                             names {id}: {title}"
                        ),
                    )
                    .with_hint(format!("to lease the node, give its full id {id}")),
                );
            }
            return self.path_target(target);
        }
        match resolved {
            Resolution::Ok(qid) => {
                let found = self.node_target(&index, &qid)?;
                notices.extend(notes);
                Ok(found)
            }
            Resolution::Missing(_) if claim => Err(missing_claim()),
            other => Err(handle_error(&index, "id", target, &other, None)),
        }
    }

    /// The node `id` a worker says `scope` is, checked in the graph here
    /// that holds the scope: its qid and lease key. Refused when the graph
    /// has the node at another path (merge the move first), names more
    /// than one node by it, or has another node at the scope. An id the
    /// graph lacks (a node so far only on a branch) keys the lease only on
    /// a node file, so nobody squats future ids on other paths.
    fn node_at_host(&self, scope: &Scope, id: &str) -> Result<(String, String, bool), GraphError> {
        // An id's own form: nothing else is ever keyed or shown.
        let well_formed = !id.is_empty()
            && id.len() <= 128
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '-'));
        if !well_formed {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "that isn't a node id",
            ));
        }
        let other = self.graph_of(scope);
        let graph = other.as_ref().unwrap_or(&self.place);
        let config = config::load(&graph.root)?;
        let index = index::build(&graph.root, &config)?;
        let bare = |q: &str| q.split_once(':').map_or(q, |(_, b)| b).to_ascii_lowercase();
        let not_here = || {
            GraphError::conflict(
                Code::CoordLeaseHeld,
                "the node id doesn't name a node file at that scope here",
            )
            .with_hint("a node is leased at its own file in a node folder")
        };
        // The node at the scope, by its bare id: another graph opening the
        // same file names its workspace differently.
        if let Some(n) = index
            .nodes
            .iter()
            .find(|n| graph.scope_for(&n.path) == *scope)
        {
            if bare(&n.qid) != bare(id) {
                return Err(not_here());
            }
            return Ok((
                n.qid.clone(),
                graph.node_key(scope, &n.qid),
                has_template_body(&n.body),
            ));
        }
        // A move: a node here under the key the scope would have, at
        // another path, whatever workspace the worker named (ids repeat
        // across node folders, and another graph names workspaces
        // differently).
        let key = graph.node_key(scope, id);
        // Keys match only when bare ids do: those first, keys only for them.
        let moved = index
            .nodes
            .iter()
            .filter(|n| bare(&n.qid) == bare(id))
            .find_map(|n| {
                let here = graph.scope_for(&n.path);
                (here != *scope && graph.node_key(&here, &n.qid) == key)
                    .then(|| (n.qid.clone(), here))
            });
        if let Some((qid, here)) = moved {
            // Where it is here goes in `path`, never the message: a node's
            // file name is anyone's to choose.
            return Err(GraphError::conflict(
                Code::CoordLeaseHeld,
                format!(
                    "the node {} is at another path here, not at the scope asked for",
                    crate::records::display_ref(&qid)
                ),
            )
            .with_hint(
                "a node is leased at the path the lease host has it; merge the move first, then \
                 claim it",
            )
            .at(here.to_string(), None));
        }
        if matches!(resolve_qid(&index, id, None), Resolution::Ambiguous(_)) {
            return Err(GraphError::ambiguous(
                "that node id names nodes in more than one workspace",
            )
            .with_hint("send the node's qualified id (`ws:id`)"));
        }
        // A node so far only on a branch (or one whose id repeats in another
        // node folder): its id keys the lease, on a node file only.
        if !graph.node_file(scope) {
            return Err(not_here());
        }
        let qid = if id.contains(':') {
            id.to_ascii_lowercase()
        } else {
            format!("root:{}", id.to_ascii_lowercase())
        };
        Ok((qid.clone(), graph.node_key(scope, &qid), false))
    }

    /// A canonical scope, relative to the repository's top, as a lease
    /// authority's host is given it: no `.`/`..`, never absolute, never
    /// under a role or a turn. A role or a turn names itself.
    pub fn canonical_target(&self, target: &str, node: Option<&str>) -> Result<Target, GraphError> {
        // A profile C node's scope as `status` lists it: `node:<uuid>`,
        // the canonical spelling only.
        if let Some(uuid) = target.strip_prefix(STORE_SCOPE_PREFIX) {
            let canonical = mdkg_format::Uuid7::parse(uuid)
                .ok()
                .filter(|u| u.to_string() == uuid);
            if canonical.is_none() {
                return Err(GraphError::usage(
                    Code::UsageInvalidArguments,
                    format!("`{target}` isn't a canonical scope"),
                )
                .with_hint(
                    "a profile C node's scope is `node:<uuid>`, lowercase, as `status` lists it",
                ));
            }
            return Ok(Target {
                scope: Scope::new(target),
                label: target.to_string(),
                missing: false,
                folder: false,
                node: None,
                qid: None,
                node_key: None,
                template_body: false,
            });
        }
        if is_named_scope(&Scope::new(target)) && !target.contains('/') {
            return self.resolve(target);
        }
        refuse_hidden(target)?;
        let bad = target.is_empty()
            || target.starts_with('/')
            || target.contains('\\')
            || target
                .trim_end_matches('/')
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
            || aliases_named(target)
            || target
                .split('/')
                .next()
                .is_some_and(|first| first.eq_ignore_ascii_case(".git"));
        if bad {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "that isn't a canonical scope",
            )
            .with_hint(
                "name a file or folder relative to the repository root, without `.`, `..` or a leading `/`",
            ));
        }
        let rel = target.trim_end_matches('/');
        let missing =
            !self.disk_base(rel).join(rel).exists() && self.in_other_worktree(rel).is_none();
        let scope = Scope::new(rel);
        // The node, where the graph holding the scope has it, is here under
        // its own path: a worker's copy renamed in its worktree names
        // another scope, so its lease must be refused, never granted beside
        // the real one.
        let (qid, node_key, template_body) = match node {
            Some(id) => {
                let (qid, node_key, template_body) = self.node_at_host(&scope, id)?;
                (Some(qid), Some(node_key), template_body)
            }
            None => (None, None, false),
        };
        Ok(Target {
            scope,
            label: rel.to_string(),
            missing,
            folder: target.ends_with('/') || self.disk_base(rel).join(rel).is_dir(),
            node: node.map(|_| false),
            qid,
            node_key,
            template_body,
        })
    }

    /// A path as a scope relative to the worktree's top folder. Relative
    /// paths start at the graph root. `.` and `..` are resolved, symlinks
    /// followed and, on a case-insensitive disk, the stored case used, so
    /// every spelling of one file names one scope. A path is missing only
    /// when no worktree of the repository has it: an agent may claim from
    /// one worktree a file that so far exists only on its branch in another.
    pub fn path_target(&self, target: &str) -> Result<Target, GraphError> {
        refuse_hidden(target)?;
        let outside = || {
            GraphError::usage(
                Code::UsagePathOutsideWorktree,
                "that path is outside this worktree",
            )
            .with_hint("claim paths inside the worktree you edit")
        };
        let raw = Path::new(target);
        // Ref mode: the graph root is the cache, which mirrors the
        // repository; a relative path outside the graph folders is a code
        // path, from the checkout's top.
        let root = match &self.mode {
            Some(m) if !m.holds(target) => self.top.clone(),
            _ => std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone()),
        };
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            root.join(raw)
        };
        let resolved = true_path(&normalize(&joined));
        let base = match &self.mode {
            Some(m) => {
                let cache = std::fs::canonicalize(m.root()).unwrap_or_else(|_| m.root().into());
                if resolved.starts_with(&cache) {
                    cache
                } else {
                    self.top.clone()
                }
            }
            None => self.top.clone(),
        };
        let rel = resolved.strip_prefix(&base).map_err(|_| outside())?;
        let rel = rel.to_string_lossy();
        let rel = if cfg!(windows) {
            rel.replace('\\', "/")
        } else {
            rel.into_owned()
        };
        let scope = Scope::new(rel.trim_end_matches('/'));
        // A path can't start like a named scope (`role:`, `run:`, in any
        // case): its lease would overlap the role's or the turn's.
        if aliases_named(scope.as_str()) {
            return Err(GraphError::usage(
                Code::MsgBadId,
                "that path would overlap a role or a turn",
            )
            .with_hint("`role:<name>` and `run:<name>` name roles and turns, never paths"));
        }
        if scope.as_str().is_empty()
            || scope.as_str() == ".git"
            || scope.as_str().starts_with(".git/")
        {
            return Err(outside());
        }
        let found = if resolved.exists() {
            Some(resolved.is_dir())
        } else {
            self.in_other_worktree(&rel)
        };
        Ok(Target {
            label: scope.to_string(),
            missing: found.is_none(),
            // Named as a folder (a trailing `/`) when no worktree has it.
            folder: found.unwrap_or(target.ends_with('/')),
            node: None,
            qid: None,
            node_key: None,
            template_body: false,
            scope,
        })
    }

    /// Whether another worktree of the repository has `rel` (relative to
    /// the top folder), and if so whether it's a folder.
    fn in_other_worktree(&self, rel: &str) -> Option<bool> {
        git::worktrees(&self.top)
            .unwrap_or_default()
            .into_iter()
            .filter(|wt| *wt != self.top)
            .map(|wt| wt.join(rel))
            .find(|p| p.exists())
            .map(|p| p.is_dir())
    }

    /// The mode a claim on `target` gets: exclusive for nodes, for anything
    /// holding the graph and when asked; otherwise the config's policy for
    /// the path relative to the graph root (its default outside the root).
    /// A path no worktree has yet reads as a folder, the stricter reading,
    /// with or without `--new` (orchestrator, 2026-10-21, option (b)): a
    /// name that turns out to be a folder can never hold shared what's
    /// exclusive inside it. A new path is shared only where the config
    /// shares everything that could be inside it (a shared `dir/**`, or a
    /// shared default with no exclusive glob reaching inside). A new file
    /// only a file glob shares (`**/*_test.go`) is exclusive, and the lease
    /// keeps that mode until its holder releases it; after that, a plain
    /// claim of the existing file reads it as a file. Roles and turns are
    /// always exclusive.
    pub fn lease_mode(&self, config: &config::Config, target: &Target, exclusive: bool) -> Mode {
        // A node is exclusive, whichever graph's file it is, including
        // a nested graph's node found by path.
        if exclusive
            || target.node.is_some()
            || target.node_key.is_some()
            || is_named_scope(&target.scope)
        {
            return Mode::Exclusive;
        }
        let path = target.scope.as_str();
        let holds_graph = target.scope.overlaps(&self.graph_scope());
        let rel = if self.prefix.is_empty() {
            Some(path)
        } else {
            path.get(..self.prefix.len())
                .filter(|p| p.eq_ignore_ascii_case(&self.prefix))
                .map(|_| &path[self.prefix.len()..])
        };
        let mode = match rel {
            _ if holds_graph => config::LeaseMode::Exclusive,
            Some(rel) => config.lease_mode(rel, target.folder || target.missing),
            None => config.leases.default,
        };
        match mode {
            config::LeaseMode::Exclusive => Mode::Exclusive,
            config::LeaseMode::Shared => Mode::Shared,
        }
    }
}

/// Expires `store`'s leases past their deadline ([`Repo::expire_due`]),
/// which needs no repository: what a role or a turn needs before a claim.
pub fn expire_due(store: &mut Store, now: u64) -> Result<(), GraphError> {
    let due = store
        .coordinator()
        .map_err(store_error)?
        .leases()
        .any(|l| l.confirmed && l.status == Status::Active && now >= l.deadline);
    if due {
        store
            .execute(&Command::ExpireDue { now })
            .map_err(store_error)?;
    }
    Ok(())
}

/// `coordination.leases` in the committed config `config show` reports,
/// never a working-tree file; the default policy while the checkout
/// commits no graph yet.
pub fn committed_lease_policy(repo: &Repo) -> Result<config::LeasePolicy, GraphError> {
    match repo.committed_config()? {
        serde_json::Value::Null => Ok(config::LeasePolicy::default()),
        committed => Ok(config::from_snapshot(committed)?.leases),
    }
}

/// Whether a coordinator store may sit in a `.git` entry of `root` or a
/// folder above it. Decided by the store, not by git: an entry that can't
/// be read, or a worktree whose repository has moved, may hold one, so it
/// counts; a readable entry without a store (a stray folder, a repository
/// that never coordinated) doesn't.
pub fn store_may_exist(root: &Path) -> Option<PathBuf> {
    root.ancestors()
        .map(|dir| dir.join(".git"))
        .find(|entry| may_hold_store(entry))
}

/// Whether `path` exists, or may: a path that can't be checked, or a
/// symlink whose target is gone (a git folder on a disk that isn't
/// mounted), counts.
fn may_exist(path: &Path) -> bool {
    match path.try_exists() {
        Ok(true) | Err(_) => true,
        Ok(false) => std::fs::symlink_metadata(path).is_ok(),
    }
}

fn may_hold_store(entry: &Path) -> bool {
    use std::io::ErrorKind::NotFound;
    let meta = match std::fs::metadata(entry) {
        Ok(meta) => meta,
        // A dangling `.git` link may lead to a store git can't reach now.
        Err(e) if e.kind() == NotFound => {
            return std::fs::symlink_metadata(entry).is_ok_and(|m| m.file_type().is_symlink());
        }
        Err(_) => return true,
    };
    // The git folder: the entry itself, or a `gitdir:` file's target.
    let gitdir = if meta.is_dir() {
        entry.to_path_buf()
    } else {
        let text = match git::read_small(entry) {
            Ok(text) => text,
            Err(_) => return true,
        };
        let Some(target) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
            return false;
        };
        let gitdir = entry.parent().unwrap_or(Path::new(".")).join(target);
        if !gitdir.try_exists().unwrap_or(false) {
            // The repository moved (`git worktree repair` fixes it): its
            // store may still be there, so fail closed.
            return true;
        }
        gitdir
    };
    // A worktree's folder names the shared one in `commondir`, whichever
    // way it was reached; the store lives there.
    let common = match git::read_small(&gitdir.join("commondir")) {
        Ok(c) => gitdir.join(c.trim()),
        Err(e) if e.kind() == NotFound => gitdir,
        Err(_) => return true,
    };
    let mdkg = common.join("mdkg");
    if !mdkg.try_exists().unwrap_or(true)
        && std::fs::symlink_metadata(&mdkg).is_ok_and(|m| m.file_type().is_symlink())
    {
        // A dangling `mdkg/` link: the store may be where it pointed.
        return true;
    }
    may_exist(&mdkg.join("coord.sqlite"))
}

/// The `.git` entries git skipped on its way from `root` up to `top` (a
/// folder git can't use, so it searched further): one that may hold a
/// store is never ignored.
fn skipped_store(root: &Path, top: &Path) -> Option<PathBuf> {
    if !root.starts_with(top) {
        return None;
    }
    root.ancestors()
        .take_while(|dir| *dir != top)
        .map(|dir| dir.join(".git"))
        .find(|entry| may_hold_store(entry))
}

/// A workspace aliased `run` or `role` would make `run:<node-id>` both a turn
/// and a node: claim and sync refuse rather than guess.
pub fn refuse_ambiguous(config: &config::Config, target: &str) -> Result<(), GraphError> {
    let Some(kind) = ["role", "run"]
        .into_iter()
        .find(|k| target.strip_prefix(k).is_some_and(|r| r.starts_with(':')))
    else {
        return Ok(());
    };
    if !config.workspaces.iter().any(|w| w.alias == kind) {
        return Ok(());
    }
    let noun = if kind == "run" { "turn" } else { "role" };
    Err(GraphError::usage(
        Code::MsgBadId,
        format!("{target} is ambiguous: a workspace is aliased `{kind}`"),
    )
    .with_hint(format!(
        "rename the `{kind}` workspace; `{kind}:` names a {noun}"
    )))
}

/// Whether a path's first segment starts like a role or a turn, in any
/// case: a lease on it would overlap `role:<name>` or `run:<name>`.
pub fn aliases_named(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or_default();
    ["role:", "run:", STORE_SCOPE_PREFIX].iter().any(|p| {
        first
            .get(..p.len())
            .is_some_and(|f| f.eq_ignore_ascii_case(p))
    })
}

pub fn named_folder(path: &str) -> GraphError {
    let first = path.split('/').next().unwrap_or_default();
    GraphError::usage(
        Code::MsgBadId,
        format!(
            "the folder `{first}` is named like a role or a turn, so its leases would overlap one"
        ),
    )
    .with_hint("rename the folder: `role:` and `run:` name roles and turns")
}

/// A `role:` or `run:` scope, or a profile C node's `node:` one: a name,
/// not a path, and always exclusive.
pub fn is_named_scope(scope: &Scope) -> bool {
    is_role_or_turn(scope) || is_store_scope(scope)
}

/// What a command acts on.
#[derive(Debug)]
pub struct Target {
    pub scope: Scope,
    /// How messages name it.
    pub label: String,
    /// A path that doesn't exist yet in any worktree.
    pub missing: bool,
    /// A path that names a folder.
    pub folder: bool,
    /// For a node: whether its file says `done`.
    pub node: Option<bool>,
    /// The node the scope is, by id: its lease holds the node whatever
    /// path another worktree gives the file.
    pub qid: Option<String>,
    /// The key its lease holds the node under, in the graph that has it.
    pub node_key: Option<String>,
    pub(crate) template_body: bool,
}

pub use crate::shown::hidden_characters;

/// The most bytes a lease's scope holds: it's shown to other actors.
const MAX_SCOPE: usize = 512;

/// Checks a scope as it will be stored, after links and node files are
/// resolved (a symlink's target or a node's file name can
/// carry what the typed text didn't). It must be ASCII, since other
/// characters can be spelled more than one way (NFC, NFD, `ſ` for `s`) and
/// each spelling would get its own lease (refused on every disk, as branch
/// names are, until scope keys are Unicode-normalized, post-v0.1); it can't
/// hold control characters, which would rewrite text around it wherever
/// it's shown; and it's bounded.
pub fn check_scope_text(scope: &Scope) -> Result<(), GraphError> {
    let s = scope.as_str();
    let (problem, hint) = if !s.is_ascii() {
        (
            "a lease's scope must be ASCII: other characters can be spelled more than one way",
            "rename the file or folder with ASCII characters to lease it",
        )
    } else if s.chars().any(|c| c.is_ascii_control()) {
        (
            "a lease's scope can't hold control characters",
            "rename the file or folder without control characters to lease it",
        )
    } else if s.len() > MAX_SCOPE {
        (
            "a lease's scope is at most 512 bytes",
            "lease a shorter path, such as a folder above it",
        )
    } else {
        return Ok(());
    };
    Err(GraphError::usage(Code::UsageInvalidArguments, problem).with_hint(hint))
}

pub fn refuse_hidden(target: &str) -> Result<(), GraphError> {
    if hidden_characters(target) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "a lease's scope can't hold control, format or bidirectional characters",
        )
        .with_hint("name the path with visible characters only"));
    }
    Ok(())
}

/// Resolves `.` and `..` without touching the disk.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The path as the disk stores it: symlinks resolved for the part that
/// exists, and each existing name in its stored case. The part that doesn't
/// exist yet is kept as given.
pub fn true_path(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (
            existing.file_name().map(ToOwned::to_owned),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
    let mut out = std::fs::canonicalize(&existing).unwrap_or(existing);
    // canonicalize keeps the case it was given; take the stored names.
    let mut cased = PathBuf::new();
    for part in out.components() {
        let name = part.as_os_str();
        let stored = std::fs::read_dir(if cased.as_os_str().is_empty() {
            Path::new("/")
        } else {
            cased.as_path()
        })
        .ok()
        .and_then(|entries| {
            let entries: Vec<_> = entries
                .filter_map(Result::ok)
                .map(|e| e.file_name())
                .collect();
            if entries.iter().any(|e| e == name) {
                return None;
            }
            entries.into_iter().find(|e| {
                e.to_string_lossy().to_lowercase() == name.to_string_lossy().to_lowercase()
            })
        });
        match stored {
            Some(s) => cased.push(s),
            None => cased.push(name),
        }
    }
    out = cased;
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    out
}

/// A handle nothing matches: one wording everywhere, without quoting
/// caller-supplied text in the diagnostic.
pub fn no_node_matches() -> GraphError {
    GraphError::not_found(Code::NodeNotFound, "no node matches that handle").with_hint(format!(
        "`{bin} search <words>` or `{bin} list` finds it; a handle is a full id, a unique id \
         prefix or a title fragment",
        bin = BIN
    ))
}

/// A slash selects path syntax in a node-or-path argument. An identity
/// ref is explicitly a node address, even though its URI contains `/`.
pub fn is_path_argument(target: &str) -> bool {
    target.contains('/') && !target.starts_with("mdkg://")
}

/// A claim of a name that's no node and no path yet: what was typed is
/// never quoted.
pub fn missing_claim() -> GraphError {
    GraphError::not_found(
        Code::CoordPathMissing,
        "no node matches that handle, and no worktree has that path",
    )
    .with_hint(format!(
        "to claim a file or folder you're about to create, claim it with `{bin} claim --new \
         <path>` (MCP: lease_claim with `new: true`), or end a folder's name with `/`; to find \
         a node, `{bin} search <words>`",
        bin = BIN
    ))
}

impl Repo {
    /// The committed configuration, cached once on this command's repository.
    pub fn committed_config(&self) -> Result<serde_json::Value, GraphError> {
        if let Some((config, _)) = self.committed.get() {
            return Ok(config.clone());
        }
        let root = if self.mode.is_some() {
            &self.top
        } else {
            &self.root
        };
        let config = mdkg_session::orchestration::config_authority_or_absent_checked(root)
            .map_err(mdkg_session::error::RunError::into_graph_error)?
            .map_or(serde_json::Value::Null, |authority| authority.config);
        Ok(self.committed.get_or_init(|| (config, None)).0.clone())
    }
}
