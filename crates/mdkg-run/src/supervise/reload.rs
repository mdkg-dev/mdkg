//! A long-running `agents up` restarts at turn boundaries: when a selected
//! agent's definition (or the config that sets its policy) changes in the
//! graph authority (the graph ref, in ref mode: R1), when its binary is
//! replaced, or when a newer build moves the coordinator store, it stops
//! admitting work, lets every worker finish its turn or queue dispatch, and
//! re-execs itself with the same arguments. The new process reads the definitions afresh and keeps each
//! agent's unfinished watch through an exec token. A store that moved
//! under an unreplaced binary stops instead: re-execing the same build
//! would only fail again.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mdkg_git as git;
use mdkg_session::RunError;
use serde::{Deserialize, Serialize};

/// Carries the drained process's watches into its re-exec. It names that
/// process's pid, which exec keeps, so a child that inherits the variable
/// doesn't adopt them: its pid differs. It isn't a credential: any process
/// of the same user can write one with its own pid, as it can run `agents
/// resume`. Either way an unresolved turn or dispatch is never adopted.
pub const EXEC_ENV: &str = "MDKG_SUPERVISOR_EXEC";

/// Carries why the drained process restarted into its re-exec, beside
/// [`EXEC_ENV`]: read only when this process inherited a token of its own,
/// so a child that inherits the variable ignores it. A separate variable,
/// so a build that reads only the token still adopts its watches.
pub const CAUSE_ENV: &str = "MDKG_SUPERVISOR_EXEC_CAUSE";

/// The variables only a re-exec sets: no agent's harness inherits them.
pub const LAUNCHER_ONLY: [&str; 2] = [EXEC_ENV, CAUSE_ENV];

/// Why a supervisor re-execed itself: what its resumed turns' prompts name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// A committed definition, or the config that sets its policy, changed.
    Definition,
    /// The mdkg binary was replaced.
    Binary,
    /// A newer build moved the coordinator store.
    Store,
}

impl Restart {
    pub fn of(reason: &Reason) -> Self {
        match reason {
            Reason::Definition(_) => Self::Definition,
            Reason::Binary => Self::Binary,
            Reason::Store(_) => Self::Store,
        }
    }

    /// Its value in [`CAUSE_ENV`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Definition => "definition",
            Self::Binary => "binary",
            Self::Store => "store",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::Definition, Self::Binary, Self::Store]
            .into_iter()
            .find(|r| r.as_str() == value)
    }

    /// What it was, for a prompt.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Definition => "your agent definition or its policy changed",
            Self::Binary => "the mdkg binary was replaced",
            Self::Store => "a newer mdkg moved the coordinator store",
        }
    }

    /// The cause this process was re-execed with: `None` without a token of
    /// its own. A re-exec by a build that set no cause is a restart all the
    /// same, so it reads as the binary's: an install is the usual one.
    pub fn inherited() -> Option<Self> {
        ExecToken::inherited()?;
        Some(
            std::env::var(CAUSE_ENV)
                .ok()
                .and_then(|v| Self::parse(&v))
                .unwrap_or(Self::Binary),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecToken {
    pub pid: u32,
    /// Each agent's watch id.
    pub watches: BTreeMap<String, String>,
}

impl ExecToken {
    /// The token this process was re-execed with, if any. One for another
    /// pid, or one that doesn't parse, is ignored.
    pub fn inherited() -> Option<Self> {
        Self::parse(&std::env::var_os(EXEC_ENV)?, std::process::id())
    }

    fn parse(value: &std::ffi::OsStr, pid: u32) -> Option<Self> {
        let token: Self = serde_json::from_str(value.to_str()?).ok()?;
        (token.pid == pid).then_some(token)
    }

    pub fn watch(&self, agent: &str) -> Option<&str> {
        self.watches.get(agent).map(String::as_str)
    }
}

/// What a supervisor's definitions come from: one pinned graph authority.
/// Local filesystem snapshots gate fresh authority reads, in both ref and
/// checkout modes. Whatever publishes a committed change counts, however it
/// got there; unchanged idle polls start no Git children.
#[derive(Debug)]
pub struct Definitions {
    /// The worktree, for naming an edit the authority doesn't hold.
    top: PathBuf,
    /// The graph root the authority is read for.
    root: PathBuf,
    prefix: String,
    agents: Vec<String>,
    paths: Vec<String>,
    seen: BTreeMap<String, String>,
    /// The pinned read's source, its committed config, and each selected
    /// agent's definition blob (`None` when it has no file of its own).
    source: String,
    config: serde_json::Value,
    blobs: BTreeMap<String, Option<String>>,
    /// A filesystem snapshot gates full authority reads in both modes.
    checkout: Option<mdkg_git::Checkout>,
    /// What the pinned authority follows, read from git's ref files; `None`
    /// where they can't tell (a reftable repository, a `commit:` source),
    /// and the repository walk gates reads instead.
    pointer: Option<Pointer>,
    inputs: std::sync::Mutex<Option<Inputs>>,
    read_at: std::sync::Mutex<Option<Instant>>,
    /// The first changed path a read found. It stays found, for every
    /// later read by any thread, so no admission between finding it and
    /// the stop it causes reads the cached inputs as unchanged.
    found: std::sync::Mutex<Option<String>>,
}

/// Bound every full authority-read attempt, including changed or unreadable inputs.
const READ_INTERVAL: Duration = Duration::from_secs(30);

/// An agent's definition file inside its worktree, as
/// the kernel names it (`mdkg_api::agents::definition::path`): the name
/// unencoded.
fn definition_path(prefix: &str, agent: &str) -> String {
    format!("{prefix}.mdkg/agents/{agent}.json")
}

impl Definitions {
    /// The first path under `.mdkg/agents/`, or `.mdkg/config.json`, that
    /// `git status` reports: an uncommitted edit, addition or deletion of
    /// any definition, selected or not, since which agents run can depend on
    /// them. A status git can't give counts as `.mdkg/agents`.
    pub fn dirty(&self) -> Option<String> {
        let config = &self.paths[0];
        let agents = format!("{}agents", config.strip_suffix("config.json")?);
        let out = git::command(&self.top)
            .args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--",
            ])
            .args([config.as_str(), agents.as_str()])
            .run(None);
        match out {
            Ok(out) if out.status.success() => out
                .stdout
                .split(|b| *b == 0)
                .find(|r| r.len() > 3)
                .map(|r| String::from_utf8_lossy(&r[3..]).into_owned()),
            _ => Some(agents),
        }
    }

    /// `top` is the worktree and `root` the graph root, at `prefix` (`""`
    /// or `sub/dir/`) inside it. What counts as a change is measured from
    /// `authority`, the read the configuration was built from.
    pub fn new(
        top: &Path,
        root: &Path,
        prefix: &str,
        agents: &[String],
        authority: &mdkg_graph::graphref::Authority,
    ) -> Self {
        let mut paths = vec![format!("{prefix}.mdkg/config.json")];
        paths.extend(agents.iter().map(|a| definition_path(prefix, a)));
        let blobs = agents
            .iter()
            .map(|a| {
                let def = authority.definitions.get(a).filter(|d| !d.inline);
                (definition_path(prefix, a), def.map(|d| d.blob.clone()))
            })
            .collect();
        let mut this = Self {
            top: top.into(),
            root: root.into(),
            prefix: prefix.into(),
            agents: agents.to_vec(),
            paths,
            seen: BTreeMap::new(),
            source: authority.source.clone(),
            config: authority.config.clone(),
            blobs,
            checkout: None,
            pointer: None,
            inputs: std::sync::Mutex::new(None),
            read_at: std::sync::Mutex::new(None),
            found: std::sync::Mutex::new(None),
        };
        this.checkout = mdkg_git::checked_worktree(top).ok();
        this.pointer = this
            .checkout
            .as_ref()
            .and_then(|c| Pointer::of(authority, &c.top, &c.common, &c.git_dir));
        this.seen = this.fingerprint(authority);
        this
    }

    /// The inputs a full read is gated on, as they are now: the authority's
    /// ref and config files where they tell ([`Pointer`]), else the
    /// repository walk. `None` when neither can be read.
    fn inputs_now(&self) -> Option<Inputs> {
        if let Some(pointed) = self.pointer.as_ref().and_then(Pointer::read) {
            return Some(Inputs::Pointed(pointed));
        }
        let checkout = self.checkout.as_ref()?;
        let walked = mdkg_git::repository_state(checkout).ok()?;
        // A reftable repository keeps its refs out of `refs/`: its table
        // list changes with every ref update.
        let tables = stamp(&checkout.common.join("reftable").join("tables.list"))?;
        Some(Inputs::Walked(walked, tables))
    }

    /// Whether what the pinned authority follows (its ref or HEAD, or the
    /// repository config) moved since the last full read, read from files
    /// with no git: an invalidation hint, never an answer. Before the first
    /// read, and when the inputs can't be read, it says yes;
    /// [`Self::changed_now`] stays the authoritative check.
    pub fn moved(&self) -> bool {
        let inputs = self.inputs.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.inputs_now();
        now.is_none() || now != *inputs
    }

    /// Each watched path's committed content in `authority`: the config as
    /// JSON, and each selected definition's blob and value. An agent the
    /// authority doesn't define has no entry.
    fn fingerprint(&self, authority: &mdkg_graph::graphref::Authority) -> BTreeMap<String, String> {
        let mut seen = BTreeMap::new();
        seen.insert(self.paths[0].clone(), authority.config.to_string());
        for agent in &self.agents {
            if let Some(def) = authority.definitions.get(agent) {
                seen.insert(
                    definition_path(&self.prefix, agent),
                    format!("{}:{}", def.blob, def.value),
                );
            }
        }
        seen
    }

    /// Whether HEAD's tree has `path`; not when HEAD can't be read.
    fn head_has(&self, path: &str) -> bool {
        git::command(&self.top)
            .args(["cat-file", "-e", &format!("HEAD:{path}")])
            .run(None)
            .is_ok_and(|out| out.status.success())
    }

    /// The pinned read's source, as `graph:<ref>@<sha12>` or
    /// `checkout:<rev>@<sha12>`.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The first watched path whose file in the worktree isn't what the
    /// pinned authority holds: an edit not committed, or committed on a
    /// branch but not published to the graph ref. A config that doesn't
    /// parse, and a file git can't hash, count as different. In ref mode a
    /// code branch needn't carry the graph, which lives on the ref (review
    /// #12068): when neither the worktree nor HEAD has the config, a file
    /// the worktree doesn't have isn't an edit. A checkout that carries the
    /// graph still warns on a deletion, committed or not (review #12257).
    pub fn differs(&self) -> Option<String> {
        let missing = |path: &str| !self.top.join(path).exists();
        let config = &self.paths[0];
        let ref_mode =
            self.source.starts_with("graph:") && missing(config) && !self.head_has(config);
        let here: Option<serde_json::Value> = std::fs::read(self.top.join(config))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        if here.as_ref() != Some(&self.config) && !(ref_mode && missing(config)) {
            return Some(config.clone());
        }
        self.blobs
            .iter()
            .find(|(path, blob)| {
                worktree_object(&self.top, path) != **blob && !(ref_mode && missing(path))
            })
            .map(|(path, _)| path.clone())
    }

    /// The first changed path, if any: added, edited or removed in the
    /// graph authority since the pinned read. An authority that can't be
    /// read now changes nothing. Full reads, including failed attempts, are
    /// separated by at least 30 seconds even when repository inputs change.
    pub fn changed(&self) -> Option<String> {
        self.read(true).ok().flatten()
    }

    /// [`Self::changed`] without the 30-second spacing, for the check
    /// before a turn is admitted: an idle supervisor woken by mail right
    /// after `agents edit` must not start that turn from the definition it
    /// read before. Unchanged repository inputs still start no Git child,
    /// and it runs once per admitted turn, never on a timer. An authority
    /// that can't be read is an error here, not "unchanged": the turn
    /// waits instead of starting from a definition that may be stale.
    pub fn changed_now(&self) -> Result<Option<String>, RunError> {
        self.read(false)
    }

    fn read(&self, spaced: bool) -> Result<Option<String>, RunError> {
        let mut inputs = self.inputs.lock().unwrap_or_else(|e| e.into_inner());
        let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        if found.is_some() {
            return Ok(found.clone());
        }
        let mut read_at = self.read_at.lock().unwrap_or_else(|e| e.into_inner());
        if spaced && read_at.is_some_and(|at| at.elapsed() < READ_INTERVAL) {
            return Ok(None);
        }
        let now = self.inputs_now();
        if now.is_some() && now == *inputs {
            return Ok(None);
        }
        *read_at = Some(Instant::now());
        drop(read_at);
        // Each full read reads the repository fresh (#13066 D2).
        mdkg_git::fresh_reads();
        // A failed read leaves the inputs as they were, so the next one
        // reads again.
        let authority = mdkg_session::orchestration::authority(&self.root)?;
        // Capture before reading: a concurrent commit is observed next poll.
        *inputs = now;
        let now = self.fingerprint(&authority);
        *found = self
            .paths
            .iter()
            .find(|p| now.get(*p) != self.seen.get(*p))
            .cloned();
        // The repository config chose another authority (another ref or
        // registered checkout) with the same definitions: what this watch
        // follows is stale, so that counts as a change too.
        if found.is_none() {
            let pointer = self
                .checkout
                .as_ref()
                .and_then(|c| Pointer::of(&authority, &c.top, &c.common, &c.git_dir));
            if pointer != self.pointer {
                *found = Some(format!("the graph authority (now {})", authority.source));
            }
        }
        Ok(found.clone())
    }
}

/// A file's identity and change times; `None` when it doesn't exist. Git
/// replaces a ref or config file by renaming a new one over it, so a write
/// changes the inode, whatever the filesystem's mtime granularity.
type Stamp = Option<(u64, u64, u64, i64, i64, i64, i64)>;

/// [`Stamp`] of `path`, or `None` when it can't be read. A folder (the
/// main checkout's `.git`) counts by its identity alone: git writes inside
/// it on every commit.
fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Some(Some((m.dev(), m.ino(), 0, 0, 0, 0, 0))),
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
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

/// The most symbolic hops a [`Pointer`] follows, as git's own limit.
const MOST_HOPS: usize = 5;
/// The most bytes a loose ref or HEAD file may hold.
const REF_FILE_CAP: u64 = 4096;
/// The most bytes a `packed-refs` file may hold for a pointer to read it.
const PACKED_REFS_CAP: u64 = 64 << 20;

/// What a full authority read is gated on (the eventasync review's F3):
/// reading the repository again only when one of these changed means
/// another lane's commit on its own branch starts no git at all.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Inputs {
    /// The authority's ref (or HEAD) resolved from git's files, and the
    /// config files that choose it.
    Pointed(Pointed),
    /// The repository walk ([`mdkg_git::repository_state`]) and a reftable
    /// repository's table list: every ref of the repository counts.
    Walked(mdkg_git::RepositoryState, Stamp),
}

/// What a [`Pointer`] read: each step of the resolution (`ref: <name>` for
/// a symbolic one, then the object id, or `absent`), and each config
/// file's [`Stamp`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pointed {
    chain: Vec<String>,
    configs: Vec<Stamp>,
}

/// Where the pinned authority's commit comes from, as git's files hold it:
/// the graph ref in ref mode (`graph:<ref>@...`), the invoking checkout's
/// HEAD (`checkout:HEAD@...`) or a registered graph checkout's
/// (`checkout:worktrees/<id>/HEAD@...`) in checkout mode. The repository
/// config chooses among them (the mode, the registration), so its files
/// count too.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pointer {
    /// The file the resolution starts at.
    start: PathBuf,
    /// The ref `start` is, when it is one (`packed-refs` may hold it).
    start_ref: Option<String>,
    /// The common folder, where loose refs and `packed-refs` are.
    common: PathBuf,
    configs: Vec<PathBuf>,
}

impl Pointer {
    /// The pointer for `authority` in `checkout`'s repository; `None` for a
    /// source git's files can't resolve alone: a reftable repository, a
    /// `commit:` read, or a name outside the shared refs.
    fn of(
        authority: &mdkg_graph::graphref::Authority,
        top: &Path,
        common: &Path,
        git_dir: &Path,
    ) -> Option<Self> {
        if !matches!(stamp(&common.join("reftable")), Some(None)) {
            return None;
        }
        // The checkout's own `.git` and its git folder's link back to it
        // count too: a worktree moved, or another added at its path, is
        // read anew.
        let mut configs = vec![
            common.join("config"),
            git_dir.join("config.worktree"),
            top.join(".git"),
            git_dir.join("gitdir"),
        ];
        let (start, start_ref) = if let Some(name) = &authority.graph_ref {
            if !authority.source.starts_with("graph:") || !shared_ref(name) {
                return None;
            }
            (common.join(name), Some(name.clone()))
        } else {
            let (name, _) = authority
                .source
                .strip_prefix("checkout:")?
                .rsplit_once('@')?;
            if name == "HEAD" {
                (git_dir.join("HEAD"), None)
            } else {
                let admin = name.strip_prefix("worktrees/")?.strip_suffix("/HEAD")?;
                if admin.is_empty() || admin.contains('/') || admin.starts_with('.') {
                    return None;
                }
                let dir = common.join("worktrees").join(admin);
                configs.push(dir.join("config.worktree"));
                // Its registration: the link to the checkout's `.git`, and
                // that `.git` itself, so a checkout removed or relinked
                // while its HEAD stays is read anew (and refused there).
                let gitdir = dir.join("gitdir");
                let link = PathBuf::from(small_file(&gitdir)??.trim());
                if !link.is_absolute() {
                    return None;
                }
                configs.push(gitdir);
                configs.push(link);
                (dir.join("HEAD"), None)
            }
        };
        Some(Self {
            start,
            start_ref,
            common: common.to_path_buf(),
            configs,
        })
    }

    /// What the pointer holds now; `None` when a file can't be read or
    /// the resolution leaves the shared refs (the caller walks instead).
    fn read(&self) -> Option<Pointed> {
        let configs = self
            .configs
            .iter()
            .map(|p| stamp(p))
            .collect::<Option<Vec<_>>>()?;
        let mut chain = Vec::new();
        let mut path = self.start.clone();
        let mut name = self.start_ref.clone();
        for _ in 0..MOST_HOPS {
            let text = match small_file(&path)? {
                Some(text) => text,
                None => match &name {
                    Some(name) => packed(&self.common, name)?.unwrap_or_else(|| "absent".into()),
                    // A HEAD file is never packed.
                    None => return None,
                },
            };
            let target = text.strip_prefix("ref:").map(|t| t.trim().to_string());
            chain.push(text);
            match target {
                None => return Some(Pointed { chain, configs }),
                Some(target) if shared_ref(&target) => {
                    path = self.common.join(&target);
                    name = Some(target);
                }
                Some(_) => return None,
            }
        }
        None
    }
}

/// Whether `name` is a ref kept in the common folder, spelled so it can't
/// leave `refs/` there: not one of git's per-worktree namespaces.
fn shared_ref(name: &str) -> bool {
    name.starts_with("refs/")
        && !["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
            .iter()
            .any(|p| name.starts_with(p))
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".." && !part.ends_with(".lock"))
        && !name.contains(['\0', '\\'])
}

/// A loose ref or HEAD file's content, trimmed: `Some(None)` when there is
/// none, `None` when it can't be read (not a small regular file).
fn small_file(path: &Path) -> Option<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.len() <= REF_FILE_CAP => {}
        Ok(_) => return None,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Some(None);
        }
        Err(_) => return None,
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Some(Some(text.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

/// `name`'s object id in `common`'s `packed-refs`: `Some(None)` when it
/// isn't there (or there is no such file), `None` when it can't be read:
/// not a regular file (a link or a FIFO, which a read could hang on), or
/// over [`PACKED_REFS_CAP`]. The caller walks the repository instead.
fn packed(common: &Path, name: &str) -> Option<Option<String>> {
    let path = common.join("packed-refs");
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() && m.len() <= PACKED_REFS_CAP => {}
        Ok(_) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    Some(
        text.lines()
            .filter(|l| !l.starts_with('#') && !l.starts_with('^'))
            .find_map(|l| {
                let (id, n) = l.split_once(' ')?;
                (n == name).then(|| id.to_string())
            }),
    )
}

/// Why a long-running watch drains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A committed definition file changed (its path).
    Definition(String),
    /// The binary this process runs, or the path that started it, was
    /// replaced: an install.
    Binary,
    /// The coordinator store is now at versions this build doesn't use
    /// (its label, `3+msg5`): a newer build upgraded it.
    Store(String),
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Definition(path) => write!(f, "{path} changed"),
            Self::Binary => f.write_str("the mdkg binary was replaced"),
            Self::Store(label) => write!(
                f,
                "the coordinator store moved to {label} (this build uses {})",
                mdkg_api::store::build_label()
            ),
        }
    }
}

/// What [`Watch::invalidated`] found, from files alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalidated {
    /// The binary, or the path that started it, was replaced.
    Binary,
    /// The coordinator store moved to these versions.
    Store(String),
    /// The authority's ref or HEAD, or the repository config, moved: a
    /// full read tells whether a definition changed.
    Authority,
}

/// Everything a long-running watch restarts on: its committed definitions,
/// its binary ([`crate::builds::BinaryWatch`]) and the store's versions.
#[derive(Debug)]
pub struct Watch {
    definitions: Definitions,
    binary: Option<crate::builds::BinaryWatch>,
    store: Option<(PathBuf, Option<String>)>,
}

impl Watch {
    /// `binary` is from [`binary_at_start`]; `store` is the coordinator
    /// store's path. A store that can't be read at start isn't watched.
    pub fn new(
        definitions: Definitions,
        binary: Option<crate::builds::BinaryWatch>,
        store: Option<PathBuf>,
    ) -> Self {
        let store = store.and_then(|path| {
            let at_start = mdkg_api::store::stored_label(&path).ok()?;
            Some((path, at_start))
        });
        Self {
            definitions,
            binary,
            store,
        }
    }

    /// The store's versions, once they're neither this build's nor those
    /// at start.
    fn store_moved(&self) -> Option<Reason> {
        let (path, at_start) = self.store.as_ref()?;
        let now = mdkg_api::store::stored_label(path).ok()??;
        (now != mdkg_api::store::build_label() && Some(&now) != at_start.as_ref())
            .then_some(Reason::Store(now))
    }

    /// Whether the binary was replaced since start.
    pub fn binary_replaced(&self) -> bool {
        self.binary.as_ref().is_some_and(|b| b.changed())
    }

    /// The first reason to restart, if any. A store counts once it holds
    /// versions other than this build's and other than at start, so this
    /// build's own upgrade of an older store doesn't.
    pub fn changed(&self) -> Option<Reason> {
        if self.binary_replaced() {
            return Some(Reason::Binary);
        }
        if let Some(reason) = self.store_moved() {
            return Some(reason);
        }
        self.definitions.changed().map(Reason::Definition)
    }

    /// The first reason to read again, from files alone (no git): the
    /// binary was replaced, the store moved, or what the pinned authority
    /// follows moved ([`Definitions::moved`]). A hint for a caller that
    /// waits on changes; [`Self::changed_now`] stays the authoritative
    /// check before a turn.
    pub fn invalidated(&self) -> Option<Invalidated> {
        if self.binary_replaced() {
            return Some(Invalidated::Binary);
        }
        if let Some(Reason::Store(label)) = self.store_moved() {
            return Some(Invalidated::Store(label));
        }
        self.definitions.moved().then_some(Invalidated::Authority)
    }

    /// [`Self::changed`], reading the definitions now whatever the
    /// spacing: the check before each turn is admitted.
    pub fn changed_now(&self) -> Result<Option<Reason>, RunError> {
        if self.binary_replaced() {
            return Ok(Some(Reason::Binary));
        }
        if let Some(reason) = self.store_moved() {
            return Ok(Some(reason));
        }
        Ok(self.definitions.changed_now()?.map(Reason::Definition))
    }
}

/// The running binary and the path that started it, fingerprinted as
/// early as the command can: a replacement before this goes unseen. `None`
/// when either can't be read.
pub fn binary_at_start() -> Option<crate::builds::BinaryWatch> {
    let exe = std::env::current_exe().ok()?;
    let invocation = invocation_path().ok()?;
    crate::builds::BinaryWatch::new(&exe, &invocation).ok()
}

/// The object id git would give `path`'s file in the worktree; `None` when
/// there's no file or it can't be hashed.
fn worktree_object(root: &Path, path: &str) -> Option<String> {
    if !root.join(path).is_file() {
        return None;
    }
    let out = git::command(root)
        .args(["hash-object", "--", path])
        .run(None)
        .ok()?;
    let id = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !id.is_empty()).then_some(id)
}

/// The commit that last changed `agent`'s definition file as of `at`, the
/// pinned authority's commit this process read; for the turn prompt. `None`
/// when there is none or it can't be read.
pub fn definition_commit(root: &Path, prefix: &str, agent: &str, at: &str) -> Option<String> {
    let path = definition_path(prefix, agent);
    let out = git::command(root)
        .args(["log", "-1", "--format=%H", at, "--"])
        .arg(format!(":(top,literal){path}"))
        .run(None)
        .ok()?;
    let sha = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(sha)
}

/// The path this process was started by: `argv[0]` when it names a file,
/// else the first `PATH` entry holding it, else the running executable.
pub fn invocation_path() -> std::io::Result<PathBuf> {
    let current = std::env::current_exe()?;
    let Some(arg0) = std::env::args_os().next().map(PathBuf::from) else {
        return Ok(current);
    };
    if arg0.components().count() > 1 {
        return Ok(arg0);
    }
    let found = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&arg0))
        .find(|p| p.is_file());
    Ok(found.unwrap_or(current))
}

/// Replaces this process with `program` and its own arguments, carrying
/// `token` and `env` over this process's whole environment, which it keeps
/// (a host's `MDKG_REFUSE_STORE_UPGRADE` included, so the new build holds
/// store upgrades as this one did). Returns only on failure.
pub fn exec(program: &Path, token: &ExecToken, env: &[(&str, String)]) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    let token = match serde_json::to_string(token) {
        Ok(token) => token,
        Err(e) => return std::io::Error::other(e),
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    std::process::Command::new(program)
        .args(args)
        .env(EXEC_ENV, token)
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_for_another_pid_or_malformed_is_ignored() {
        let watch = uuid::Uuid::now_v7().to_string();
        let token = ExecToken {
            pid: 42,
            watches: BTreeMap::from([("alice".to_string(), watch.clone())]),
        };
        let text = serde_json::to_string(&token).unwrap();
        assert_eq!(ExecToken::parse(text.as_ref(), 42), Some(token.clone()));
        assert_eq!(ExecToken::parse(text.as_ref(), 43), None);
        assert_eq!(ExecToken::parse("{".as_ref(), 42), None);
        assert_eq!(token.watch("alice"), Some(watch.as_str()));
        assert_eq!(token.watch("bob"), None);
    }

    /// A supervisor's re-exec (its binary replaced, a definition changed)
    /// keeps its whole environment, the host's refuse-upgrade switch
    /// included, so the new build refuses store upgrades as the old one
    /// did. The test binary re-runs itself as the supervisor, which
    /// re-execs into a script that prints its environment.
    #[test]
    fn a_re_exec_keeps_the_environment_and_the_refuse_upgrade_switch() {
        const CHILD: &str = "MDKG_TEST_REEXEC_INTO";
        if let Some(script) = std::env::var_os(CHILD) {
            let token = ExecToken {
                pid: std::process::id(),
                watches: BTreeMap::new(),
            };
            let error = exec(
                Path::new(&script),
                &token,
                &[(CAUSE_ENV, Restart::Binary.as_str().to_string())],
            );
            panic!("exec failed: {error}");
        }
        let dir = std::env::temp_dir().join(format!("mdkg-reexec-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("print-env");
        std::fs::write(&script, "#!/bin/sh\nexec /usr/bin/env\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A synthetic environment only: the child, and the script it
        // re-execs into, print nothing this test's own process inherited
        // (review 1 F1). `KEPT` stands for any variable the host set.
        const KEPT: &str = "MDKG_TEST_REEXEC_KEPT";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "supervise::reload::tests::a_re_exec_keeps_the_environment_and_the_refuse_upgrade_switch",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env(CHILD, &script)
            .env(KEPT, "kept")
            .env(mdkg_api::host::REFUSE_UPGRADE_ENV, "1")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        // Only the markers under test are reported.
        let stdout = String::from_utf8_lossy(&out.stdout);
        let markers: Vec<&str> = stdout
            .lines()
            .filter(|l| l.starts_with("MDKG_") && !l.starts_with(CHILD))
            .collect();
        assert!(out.status.success(), "the re-exec failed: {markers:?}");
        for want in [
            format!("{}=1", mdkg_api::host::REFUSE_UPGRADE_ENV),
            format!("{KEPT}=kept"),
            format!("{CAUSE_ENV}=binary"),
        ] {
            assert!(markers.contains(&want.as_str()), "{want}: {markers:?}");
        }
        assert!(
            markers
                .iter()
                .any(|l| l.starts_with(&format!("{EXEC_ENV}="))),
            "{markers:?}"
        );
    }

    #[test]
    fn a_restart_cause_round_trips_and_names_its_reason() {
        for (reason, cause) in [
            (Reason::Definition("x".into()), Restart::Definition),
            (Reason::Binary, Restart::Binary),
            (Reason::Store("3+msg5".into()), Restart::Store),
        ] {
            assert_eq!(Restart::of(&reason), cause);
            assert_eq!(Restart::parse(cause.as_str()), Some(cause));
        }
        assert_eq!(Restart::parse("rotation"), None);
    }

    /// A throwaway checkout-mode repository whose committed graph holds
    /// `.mdkg/agents/<name>.json` files.
    struct Repo(PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Repo {
        fn new() -> Self {
            Self::init(&[]).expect("git init")
        }

        /// A fixture made with `git init <extra>`; `None` when this git
        /// refuses `extra` (an older git without reftable).
        fn init(extra: &[&str]) -> Option<Self> {
            let dir = std::env::temp_dir().join(format!("mdkg-reload-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(dir.join(".mdkg/agents")).expect("fixture");
            let repo = Self(std::fs::canonicalize(dir).expect("canonical"));
            let mut init = vec!["init", "-q", "-b", "main"];
            init.extend(extra);
            if !git_status(&repo.0, &init).success() {
                return None;
            }
            std::fs::write(repo.0.join(".mdkg/config.json"), "{}").expect("config");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-q", "-m", "graph"]);
            Some(repo)
        }

        fn git(&self, args: &[&str]) {
            git_in(&self.0, args);
        }

        fn definition(text: &str) -> String {
            serde_json::json!({"schema":"mdkg.agent.v1","harness":"claude",
                "role":"reviewer","instructions":text})
            .to_string()
        }

        fn commit(&self, agent: &str, text: &str) {
            std::fs::write(
                self.0.join(format!(".mdkg/agents/{agent}.json")),
                Self::definition(text),
            )
            .expect("definition");
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", text]);
        }

        fn authority(&self) -> mdkg_graph::graphref::Authority {
            mdkg_session::orchestration::authority(&self.0).expect("authority")
        }

        fn definitions(
            &self,
            agents: &[&str],
            authority: &mdkg_graph::graphref::Authority,
        ) -> Definitions {
            let agents: Vec<String> = agents.iter().map(|a| a.to_string()).collect();
            Definitions::new(&self.0, &self.0, "", &agents, authority)
        }
    }

    /// git in `dir`, with no user or system config.
    fn git_command(dir: &Path, args: &[&str]) -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args);
        command
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let out = git_command(dir, args).output().expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn git_status(dir: &Path, args: &[&str]) -> std::process::ExitStatus {
        git_command(dir, args).output().expect("git").status
    }

    /// Advance only the read limiter; the filesystem and authority reads remain real.
    fn after_read_interval(definitions: &Definitions) -> Option<String> {
        *definitions.read_at.lock().unwrap() = Some(Instant::now() - READ_INTERVAL);
        definitions.changed()
    }

    #[test]
    fn an_edit_committed_after_the_pinned_read_reloads() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let pinned = repo.authority();
        // Committed after the read the configuration was built from.
        repo.commit("alice", "second");
        let definitions = repo.definitions(&["alice"], &pinned);
        assert_eq!(
            definitions.changed().as_deref(),
            Some(".mdkg/agents/alice.json")
        );
        let definitions = repo.definitions(&["alice"], &repo.authority());
        assert_eq!(definitions.changed(), None);
        // The committed config counts too.
        std::fs::write(repo.0.join(".mdkg/config.json"), "{\"projections\":[]}").unwrap();
        repo.git(&["commit", "-qam", "config"]);
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/config.json")
        );
    }

    /// The check before a turn reads an edit made inside the poll's
    /// 30-second spacing, and starts no git child while nothing changed.
    #[test]
    fn the_check_before_a_turn_reads_an_edit_inside_the_spacing() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        assert_eq!(definitions.changed(), None);
        assert_eq!(definitions.changed_now().unwrap(), None);
        let before = mdkg_git::git_runs();
        for _ in 0..10 {
            assert_eq!(definitions.changed_now().unwrap(), None);
        }
        assert_eq!(mdkg_git::git_runs(), before, "unchanged inputs: no git");
        repo.commit("alice", "second");
        // Inside the spacing, the poll doesn't read it; the check does.
        assert_eq!(definitions.changed(), None);
        assert_eq!(
            definitions.changed_now().unwrap().as_deref(),
            Some(".mdkg/agents/alice.json")
        );
        // Found stays found for every later read, spaced or not, though
        // the inputs it cached are now current (review F1).
        for _ in 0..3 {
            assert_eq!(
                definitions.changed_now().unwrap().as_deref(),
                Some(".mdkg/agents/alice.json")
            );
            assert_eq!(
                definitions.changed().as_deref(),
                Some(".mdkg/agents/alice.json")
            );
        }
    }

    /// A committed edit the check can't read isn't "unchanged": the turn
    /// waits (review F2).
    #[test]
    fn the_check_before_a_turn_reports_an_unreadable_authority() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        std::fs::write(repo.0.join(".mdkg/config.json"), "{not JSON").unwrap();
        repo.git(&["commit", "-qam", "broken config"]);
        assert!(definitions.changed_now().is_err());
        assert!(definitions.changed_now().is_err(), "it reads again");
        std::fs::write(repo.0.join(".mdkg/config.json"), "{\"projections\":[]}").unwrap();
        repo.git(&["commit", "-qam", "repair config"]);
        assert_eq!(
            definitions.changed_now().unwrap().as_deref(),
            Some(".mdkg/config.json")
        );
    }

    /// Another lane's commit on its own branch, and a `pack-refs` that
    /// moves the authority's branch into `packed-refs`, start no git in a
    /// poll or a check before a turn: only a commit the authority follows
    /// reads (the eventasync review's F3).
    #[test]
    fn a_commit_on_another_branch_starts_no_git() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        assert!(definitions.pointer.is_some(), "checkout mode follows HEAD");
        assert_eq!(definitions.changed(), None);
        assert!(!definitions.moved());
        let lane = std::env::temp_dir().join(format!("mdkg-reload-lane-{}", uuid::Uuid::now_v7()));
        let lane_arg = lane.to_str().expect("utf-8");
        repo.git(&["worktree", "add", "-q", "-b", "lane", lane_arg]);
        let before = mdkg_git::git_runs();
        std::fs::write(
            lane.join(".mdkg/agents/alice.json"),
            Repo::definition("on the lane's branch"),
        )
        .unwrap();
        git_in(&lane, &["commit", "-qam", "lane"]);
        repo.git(&["pack-refs", "--all"]);
        assert!(
            !repo.0.join(".git/refs/heads/main").exists(),
            "main is packed"
        );
        for _ in 0..3 {
            assert_eq!(after_read_interval(&definitions), None);
            assert_eq!(definitions.changed_now().unwrap(), None);
        }
        assert!(!definitions.moved());
        assert_eq!(mdkg_git::git_runs(), before, "another branch: no git");
        // A commit on the branch HEAD follows reads, and finds the edit.
        repo.commit("alice", "second");
        assert!(definitions.moved());
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/agents/alice.json")
        );
        repo.git(&["worktree", "remove", "--force", lane_arg]);
    }

    /// A restart the check before a turn finds records the supervisor's
    /// `draining` (`reason: restart`), as one the watcher's poll finds
    /// does, and only once: the watcher finding it too, or a signal after
    /// it, records no second.
    #[test]
    fn a_restart_found_before_a_turn_records_draining_once() {
        use super::super::{control, events, files::Scratch, registry::Registered};
        let repo = Repo::new();
        repo.commit("alice", "first");
        let scratch = Scratch::new("restart-draining");
        let run = scratch.run_dir();
        let supervisor = Registered::register(&run, &["alice".to_string()], None, None)
            .unwrap()
            .expect("registered");
        let c = control::Control::default();
        c.set_supervisor(std::sync::Arc::new(supervisor));
        c.restart_on(std::sync::Arc::new(Watch::new(
            repo.definitions(&["alice"], &repo.authority()),
            None,
            None,
        )));
        let draining = || {
            events::read(&run, None, 100)
                .unwrap()
                .events
                .into_iter()
                .filter(|e| e.event == events::Kind::Draining)
                .collect::<Vec<_>>()
        };
        let admit = || control::with_control(Some(&c), control::admit_turn);
        assert!(matches!(admit(), control::Admit::Yes));
        assert!(draining().is_empty(), "nothing changed yet");

        repo.commit("alice", "second");
        assert!(matches!(admit(), control::Admit::Stop));
        let found = draining();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].reason.as_deref(), Some("restart"));
        assert!(found[0].agent.is_none(), "the supervisor's: {found:?}");
        assert!(c.restart().is_some());

        c.note_draining("restart");
        c.note_draining("signal");
        assert_eq!(draining().len(), 1);
    }

    /// The files-only check names what moved, and starts no git: nothing
    /// before a commit HEAD follows, the authority after it, and a full
    /// read settles it.
    #[test]
    fn invalidated_names_a_moved_authority_from_files_alone() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let watch = Watch::new(repo.definitions(&["alice"], &repo.authority()), None, None);
        assert_eq!(watch.changed(), None);
        let before = mdkg_git::git_runs();
        assert_eq!(watch.invalidated(), None);
        repo.commit("alice", "second");
        assert_eq!(watch.invalidated(), Some(Invalidated::Authority));
        assert_eq!(mdkg_git::git_runs(), before, "files alone");
        assert_eq!(
            watch.changed_now().unwrap(),
            Some(Reason::Definition(".mdkg/agents/alice.json".into()))
        );
        assert_eq!(watch.invalidated(), None, "read: settled");
    }

    /// Ref mode: a commit on the checkout's branch starts no git; moving
    /// the graph ref reads.
    #[test]
    fn in_ref_mode_only_the_graph_ref_starts_a_read() {
        let repo = Repo::new();
        let id = "0192f3a0-0000-7000-8000-000000000002";
        std::fs::write(
            repo.0.join(".mdkg/config.json"),
            serde_json::json!({"schema_version": 3, "format_version": "0.7", "graph_id": id})
                .to_string(),
        )
        .unwrap();
        repo.commit("alice", "first");
        repo.git(&["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
        repo.git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
        repo.git(&[
            "config",
            &format!("mdkg.graph.{id}.ref"),
            "refs/heads/mdkg-graph",
        ]);
        let definitions = repo.definitions(&["alice"], &repo.authority());
        let pointer = definitions
            .pointer
            .as_ref()
            .expect("ref mode follows the ref");
        assert_eq!(pointer.start_ref.as_deref(), Some("refs/heads/mdkg-graph"));
        assert_eq!(definitions.changed(), None);
        let before = mdkg_git::git_runs();
        repo.commit("alice", "second");
        assert_eq!(after_read_interval(&definitions), None);
        assert_eq!(
            mdkg_git::git_runs(),
            before,
            "the branch isn't the authority"
        );
        repo.git(&["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
        assert!(definitions.moved());
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/agents/alice.json")
        );
    }

    /// The repository config switches the authority to another graph ref
    /// holding the same definitions: what the watch follows is stale, so
    /// the check before a turn reports it (and the supervisor restarts on
    /// the new authority) instead of watching the old ref.
    #[test]
    fn switching_the_authority_to_another_ref_counts_as_a_change() {
        let repo = Repo::new();
        let id = "0192f3a0-0000-7000-8000-000000000003";
        std::fs::write(
            repo.0.join(".mdkg/config.json"),
            serde_json::json!({"schema_version": 3, "format_version": "0.7", "graph_id": id})
                .to_string(),
        )
        .unwrap();
        repo.commit("alice", "first");
        for name in ["refs/heads/mdkg-graph", "refs/heads/mdkg-graph-2"] {
            repo.git(&["update-ref", name, "HEAD"]);
        }
        let point = |name: &str| {
            repo.git(&["config", "mdkg.graph.ref", name]);
            repo.git(&["config", &format!("mdkg.graph.{id}.ref"), name]);
        };
        point("refs/heads/mdkg-graph");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        assert_eq!(definitions.changed_now().unwrap(), None);
        point("refs/heads/mdkg-graph-2");
        let found = definitions.changed_now().unwrap().expect("a change");
        assert!(
            found.starts_with("the graph authority (now graph:refs/heads/mdkg-graph-2@"),
            "{found}"
        );
    }

    /// A reftable repository keeps its refs out of git's ref files: the
    /// watch walks the repository and its table list, and still reloads.
    #[test]
    fn a_reftable_repository_still_reloads() {
        let Some(repo) = Repo::init(&["--ref-format=reftable"]) else {
            eprintln!("this git makes no reftable repository: skipped");
            return;
        };
        repo.commit("alice", "first");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        assert!(definitions.pointer.is_none(), "reftable: no ref files");
        assert_eq!(definitions.changed(), None);
        assert!(!definitions.moved());
        repo.commit("alice", "second");
        assert!(definitions.moved());
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/agents/alice.json")
        );
    }

    /// The ref-file reading itself: symbolic hops, `packed-refs`, absence,
    /// and what it refuses (per-worktree refs, loops, a name that leaves
    /// the worktrees folder).
    #[test]
    fn a_pointer_reads_loose_and_packed_refs_and_refuses_the_rest() {
        let dir = std::env::temp_dir().join(format!("mdkg-pointer-{}", uuid::Uuid::now_v7()));
        let common = dir.join("common");
        std::fs::create_dir_all(common.join("refs/heads")).unwrap();
        std::fs::create_dir_all(common.join("worktrees/w1")).unwrap();
        let authority = |source: &str, graph_ref: Option<&str>| mdkg_graph::graphref::Authority {
            source: source.into(),
            graph_ref: graph_ref.map(String::from),
            commit: String::new(),
            graph_id: String::new(),
            config: serde_json::Value::Null,
            definitions: BTreeMap::new(),
            agents: Box::default(),
        };
        let oid = "a".repeat(40);
        let head = Pointer::of(
            &authority("checkout:HEAD@aaaaaaaaaaaa", None),
            &dir,
            &common,
            &common,
        )
        .expect("HEAD");
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(common.join("refs/heads/main"), format!("{oid}\n")).unwrap();
        let read = head.read().expect("loose");
        assert_eq!(
            read.chain,
            ["ref: refs/heads/main".to_string(), oid.clone()]
        );
        // Packed: the same object id, so the same reading.
        std::fs::remove_file(common.join("refs/heads/main")).unwrap();
        std::fs::write(
            common.join("packed-refs"),
            format!(
                "# pack-refs with: peeled fully-peeled sorted\n{oid} refs/heads/main\n^{}\n",
                "b".repeat(40)
            ),
        )
        .unwrap();
        assert_eq!(head.read(), Some(read));
        // Gone from both: a definite reading, not a failure.
        std::fs::write(common.join("packed-refs"), "").unwrap();
        assert_eq!(
            head.read()
                .expect("absent")
                .chain
                .last()
                .map(String::as_str),
            Some("absent")
        );
        // A `packed-refs` that isn't a regular file (a FIFO, which a read
        // would hang on, or a link) is left to the repository walk.
        std::fs::remove_file(common.join("packed-refs")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(common.join("packed-refs"))
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(head.read(), None, "a FIFO");
        std::fs::remove_file(common.join("packed-refs")).unwrap();
        std::fs::write(dir.join("elsewhere"), format!("{oid} refs/heads/main\n")).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), common.join("packed-refs")).unwrap();
        assert_eq!(head.read(), None, "a link");
        std::fs::remove_file(common.join("packed-refs")).unwrap();
        // A per-worktree ref, or a loop, is left to the repository walk.
        std::fs::write(common.join("HEAD"), "ref: refs/worktree/x\n").unwrap();
        assert_eq!(head.read(), None);
        std::fs::write(common.join("HEAD"), "ref: refs/heads/a\n").unwrap();
        std::fs::write(common.join("refs/heads/a"), "ref: refs/heads/a\n").unwrap();
        assert_eq!(head.read(), None);
        // A registered graph checkout's HEAD, its own config file and its
        // registration: the link and the checkout's `.git` it names.
        let admin = common.join("worktrees/w1");
        assert!(
            Pointer::of(
                &authority("checkout:worktrees/w1/HEAD@aaaaaaaaaaaa", None),
                &dir,
                &common,
                &common,
            )
            .is_none(),
            "no gitdir: left to the repository walk"
        );
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", dir.join("w1/.git").display()),
        )
        .unwrap();
        let registered = Pointer::of(
            &authority("checkout:worktrees/w1/HEAD@aaaaaaaaaaaa", None),
            &dir,
            &common,
            &common,
        )
        .expect("registered");
        assert_eq!(registered.start, common.join("worktrees/w1/HEAD"));
        for config in [
            admin.join("config.worktree"),
            admin.join("gitdir"),
            dir.join("w1/.git"),
        ] {
            assert!(registered.configs.contains(&config), "{config:?}");
        }
        for source in [
            "checkout:worktrees/../HEAD@aaaaaaaaaaaa",
            "checkout:worktrees/a/b/HEAD@aaaaaaaaaaaa",
            "checkout:refs/heads/main@aaaaaaaaaaaa",
            "commit:aaaaaaaaaaaa",
        ] {
            assert!(
                Pointer::of(&authority(source, None), &dir, &common, &common).is_none(),
                "{source}"
            );
        }
        assert!(
            Pointer::of(
                &authority("graph:refs/../x@aaaaaaaaaaaa", Some("refs/../x")),
                &dir,
                &common,
                &common
            )
            .is_none()
        );
        // A reftable repository: no pointer at all.
        std::fs::create_dir_all(common.join("reftable")).unwrap();
        assert!(
            Pointer::of(
                &authority("checkout:HEAD@aaaaaaaaaaaa", None),
                &dir,
                &common,
                &common
            )
            .is_none()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_name_with_a_colon_is_watched_at_its_own_path() {
        let repo = Repo::new();
        repo.commit("codex:pr19", "first");
        let first = mdkg_git::commit_of(&repo.0, "HEAD").expect("head");
        let pinned = repo.authority();
        assert_eq!(
            definition_commit(&repo.0, "", "codex:pr19", &pinned.commit).as_deref(),
            Some(first.as_str())
        );
        let definitions = repo.definitions(&["codex:pr19"], &pinned);
        assert_eq!(definitions.changed(), None);
        repo.commit("codex:pr19", "second");
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/agents/codex:pr19.json")
        );
        // The prompt still names the commit the pinned read came from.
        assert_eq!(
            definition_commit(&repo.0, "", "codex:pr19", &pinned.commit).as_deref(),
            Some(first.as_str())
        );
    }

    #[test]
    fn an_uncommitted_definition_edit_is_named_and_never_reloads() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        assert_eq!(definitions.differs(), None);
        let file = repo.0.join(".mdkg/agents/alice.json");
        std::fs::write(&file, "edited").expect("edit");
        assert_eq!(
            definitions.differs().as_deref(),
            Some(".mdkg/agents/alice.json")
        );
        // Only committed authority reloads.
        assert_eq!(definitions.changed(), None);
        std::fs::remove_file(&file).expect("remove");
        assert_eq!(
            definitions.differs().as_deref(),
            Some(".mdkg/agents/alice.json")
        );
        std::fs::write(&file, Repo::definition("first")).expect("restore");
        assert_eq!(definitions.differs(), None);
        std::fs::write(repo.0.join(".mdkg/config.json"), "{\"x\":1}").unwrap();
        assert_eq!(definitions.differs().as_deref(), Some(".mdkg/config.json"));
    }

    /// Ref mode: the graph ref is the authority, so a definition committed
    /// on the worktree's branch but never published still differs (review
    /// #11614); and a poll reads no further while the ref's tip is the
    /// pinned commit.
    #[test]
    fn in_ref_mode_a_branch_commit_differs_and_only_the_ref_reloads() {
        let repo = Repo::new();
        let id = "0192f3a0-0000-7000-8000-000000000001";
        std::fs::write(
            repo.0.join(".mdkg/config.json"),
            serde_json::json!({"schema_version": 3, "format_version": "0.7", "graph_id": id})
                .to_string(),
        )
        .unwrap();
        repo.commit("alice", "first");
        repo.git(&["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
        repo.git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
        repo.git(&[
            "config",
            &format!("mdkg.graph.{id}.ref"),
            "refs/heads/mdkg-graph",
        ]);
        let pinned = repo.authority();
        assert_eq!(pinned.graph_ref.as_deref(), Some("refs/heads/mdkg-graph"));
        let definitions = repo.definitions(&["alice"], &pinned);
        assert!(
            definitions.source().starts_with("graph:"),
            "{}",
            definitions.source()
        );
        assert_eq!(definitions.differs(), None);
        // Committed on the branch, not published: HEAD and the worktree
        // agree, the authority doesn't.
        repo.commit("alice", "second");
        assert_eq!(
            definitions.differs().as_deref(),
            Some(".mdkg/agents/alice.json")
        );
        assert_eq!(definitions.changed(), None);
        // A checkout that carries the graph warns on a deletion, whether
        // it's committed or not (review #12257)...
        let file = repo.0.join(".mdkg/agents/alice.json");
        let kept = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        let alice = Some(".mdkg/agents/alice.json");
        assert_eq!(definitions.differs().as_deref(), alice);
        repo.git(&["commit", "-qam", "drop alice"]);
        assert_eq!(definitions.differs().as_deref(), alice);
        repo.git(&["revert", "--no-edit", "HEAD"]);
        assert_eq!(std::fs::read(&file).unwrap(), kept);
        // ...but a code branch that doesn't carry it isn't an edit (review
        // #12068): a worktree of a commit with no graph at all.
        let empty_tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let out = std::process::Command::new("git")
            .current_dir(&repo.0)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["commit-tree", empty_tree, "-m", "code"])
            .output()
            .expect("commit-tree");
        let code = String::from_utf8(out.stdout).unwrap().trim().to_string();
        let checkout = repo.0.join(".worktrees/code");
        repo.git(&[
            "worktree",
            "add",
            "-q",
            "--detach",
            checkout.to_str().unwrap(),
            &code,
        ]);
        let elsewhere = Definitions::new(
            &checkout,
            &repo.0,
            "",
            &["alice".to_string()],
            &repo.authority(),
        );
        assert!(elsewhere.source().starts_with("graph:"));
        assert_eq!(elsewhere.differs(), None);
        repo.git(&["worktree", "remove", "--force", checkout.to_str().unwrap()]);
        // Published: the tip moved, so it reloads once the read interval expires.
        repo.git(&["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/agents/alice.json")
        );
        // The repository now names another ref, holding another definition.
        let definitions = repo.definitions(&["alice"], &repo.authority());
        repo.commit("alice", "third");
        repo.git(&["update-ref", "refs/heads/other", "HEAD"]);
        repo.git(&["config", "mdkg.graph.ref", "refs/heads/other"]);
        repo.git(&[
            "config",
            &format!("mdkg.graph.{id}.ref"),
            "refs/heads/other",
        ]);
        // A repository config change invalidates the snapshot, even when
        // the originally pinned ref has not moved. The read interval still applies.
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/agents/alice.json")
        );
    }

    /// In checkout mode unchanged inputs skip full authority reads too.
    #[test]
    fn unchanged_checkout_polls_skip_full_reads() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        let before = mdkg_git::fresh_reads_count();
        assert_eq!(definitions.changed(), None);
        let after = mdkg_git::fresh_reads_count();
        assert!(after > before);
        for _ in 0..20 {
            assert_eq!(after_read_interval(&definitions), None);
        }
        assert_eq!(mdkg_git::fresh_reads_count(), after);
    }

    #[test]
    fn idle_reload_polls_spawn_no_git_in_checkout_or_ref_mode() {
        for ref_mode in [false, true] {
            let repo = Repo::new();
            std::fs::write(
                repo.0.join(".mdkg/config.json"),
                serde_json::json!({
                    "schema_version": 3, "format_version": "0.7",
                    "graph_id": "0192f3a0-0000-7000-8000-000000000001"
                })
                .to_string(),
            )
            .unwrap();
            repo.commit("alice", "first");
            if ref_mode {
                repo.git(&["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
                repo.git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
                repo.git(&[
                    "config",
                    "mdkg.graph.0192f3a0-0000-7000-8000-000000000001.ref",
                    "refs/heads/mdkg-graph",
                ]);
            }
            let definitions = repo.definitions(&["alice"], &repo.authority());
            assert_eq!(definitions.changed(), None);
            let before = mdkg_git::git_runs();
            for _ in 0..30 {
                assert_eq!(after_read_interval(&definitions), None);
            }
            assert_eq!(
                mdkg_git::git_runs(),
                before,
                "idle reload starts no git child"
            );
            // Other branches can change at every supervisor poll. The
            // authority follows none of them, so no poll reads, inside the
            // full-read interval or after it (the eventasync review's F3).
            let authority = repo.authority();
            let oid = authority.commit.clone();
            let definitions = repo.definitions(&["alice"], &authority);
            assert_eq!(definitions.changed(), None);
            // Fixture setup above may read Git; measure only supervisor polls.
            let before = mdkg_git::git_runs();
            let reads_before = mdkg_git::fresh_reads_count();
            for i in 0..30 {
                std::fs::write(
                    repo.0.join(format!(".git/refs/heads/unrelated-{i}")),
                    format!("{oid}\n"),
                )
                .unwrap();
                assert_eq!(definitions.changed(), None);
            }
            assert_eq!(
                mdkg_git::git_runs(),
                before,
                "unrelated churn starts no child inside the interval"
            );
            assert_eq!(mdkg_git::fresh_reads_count(), reads_before);
            *definitions.read_at.lock().unwrap() =
                Some(Instant::now() - (READ_INTERVAL - Duration::from_secs(1)));
            assert_eq!(definitions.changed(), None, "29 seconds is still too soon");
            assert_eq!(mdkg_git::git_runs(), before);
            assert_eq!(after_read_interval(&definitions), None);
            assert_eq!(mdkg_git::fresh_reads_count(), reads_before);
            assert_eq!(
                mdkg_git::git_runs(),
                before,
                "an unrelated branch never starts a read"
            );
        }
    }

    /// A linked worktree replaced at the same path between two polls (moved
    /// away, and another branch added where it was) is read as it is now,
    /// not through the check the first poll kept.
    #[test]
    fn a_worktree_replaced_at_its_path_is_read_anew() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let live = repo.0.join("wt/live");
        let moved = repo.0.join("wt/moved");
        let live_path = live.to_str().unwrap();
        repo.git(&["worktree", "add", "-q", "-b", "a", live_path, "HEAD"]);
        let pinned = mdkg_session::orchestration::authority(&live).expect("authority");
        let definitions = Definitions::new(&live, &live, "", &["alice".to_string()], &pinned);
        assert_eq!(definitions.changed(), None);
        repo.git(&["worktree", "move", live_path, moved.to_str().unwrap()]);
        repo.commit("alice", "second");
        repo.git(&["worktree", "add", "-q", "-b", "b", live_path, "HEAD"]);
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/agents/alice.json")
        );
    }

    #[test]
    fn an_authority_that_cant_be_read_changes_nothing() {
        let repo = Repo::new();
        repo.commit("alice", "first");
        let definitions = repo.definitions(&["alice"], &repo.authority());
        std::fs::write(repo.0.join(".mdkg/config.json"), "{not JSON").unwrap();
        repo.git(&["commit", "-qam", "broken config"]);
        let before = mdkg_git::fresh_reads_count();
        assert_eq!(definitions.changed(), None);
        let after = mdkg_git::fresh_reads_count();
        assert_eq!(after, before + 1, "the failed read was attempted");
        let git_before = mdkg_git::git_runs();
        for _ in 0..30 {
            assert_eq!(definitions.changed(), None);
        }
        assert_eq!(mdkg_git::fresh_reads_count(), after);
        assert_eq!(
            mdkg_git::git_runs(),
            git_before,
            "failed reads are throttled"
        );
        assert_eq!(after_read_interval(&definitions), None);
        assert_eq!(
            mdkg_git::fresh_reads_count(),
            after + 1,
            "failure retries after the interval"
        );
        // Repair is picked up on the next permitted read, rather than pinned to failure.
        std::fs::write(repo.0.join(".mdkg/config.json"), "{\"projections\":[]}").unwrap();
        repo.git(&["commit", "-qam", "repair config"]);
        assert_eq!(definitions.changed(), None);
        assert_eq!(
            after_read_interval(&definitions).as_deref(),
            Some(".mdkg/config.json")
        );
    }
}
