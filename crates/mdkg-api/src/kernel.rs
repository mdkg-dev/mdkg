//! The kernel handle a host keeps, and the graphs it opens by their exact
//! roots.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use mdkg_coord_sqlite::{CheckedStore, ReadOnlyOpen, SideFileCreated, Store, StoreError, Upgrade};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::registry::StoreOpening;

/// This crate's version: the workspace's.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The coordinator store's schema version this build reads and writes.
pub use mdkg_coord_sqlite::SCHEMA_VERSION as STORE_SCHEMA_VERSION;
/// The mail tables' schema version this build reads and writes.
pub use mdkg_coord_sqlite::mail::MAIL_SCHEMA_VERSION;
/// The graph format this build reads and writes.
pub use mdkg_graph::config::FORMAT_VERSION_07 as GRAPH_FORMAT;

/// How a kernel runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    /// The lease TTL a store this kernel creates gets.
    pub lease_ttl_ms: u64,
    /// The build of the program that links the kernel, which `agents
    /// status` compares with the launchers' and MCP servers' it finds
    /// running: by default this crate's version, with no commit or date.
    pub build: mdkg_session::builds::Build,
    /// The program git runs as the node-file merge driver that `init`
    /// registers (`<it> merge-driver node`), as the host's users run it: a
    /// host that ships the driver passes it. `None` (the default): `init`
    /// registers no driver, and the host's own install does. The kernel
    /// holds no launcher program: the `mdkg` program agents' turns run is
    /// the launcher's to name.
    pub merge_driver: Option<PathBuf>,
    /// The clock a call reads time from, in milliseconds since the Unix
    /// epoch: by default the system's. A host that pins time for its tests
    /// passes its own; the kernel reads no environment.
    pub clock: fn() -> u64,
    /// How often an armed doorbell checks for writes that did not ring.
    /// `None` (the default) or zero disables the timed safety look.
    pub wake_safety_poll: Option<std::time::Duration>,
    /// The launcher's check of an agent definition's launcher-owned
    /// section (harness, model, effort, sandbox and the rest), which
    /// `agents add` and `edit` run before writing
    /// ([`crate::agents::definition`]): a host that runs agents passes its
    /// launcher's. `None` (the default): the kernel checks its own record
    /// (name, role, reports_to) and keeps the section as given.
    pub launcher_definition: Option<crate::agents::definition::LauncherCheck>,
    /// The launcher's read of a committed agent definition's
    /// launcher-owned section, which the kernel's readers of committed
    /// definitions run ([`crate::agents::definition::LauncherRead`]): the
    /// entry ops' class read refuses every class when it
    /// refuses one, and `goal current` and `goal next` take each agent's
    /// goal from it. `None` (the default): the kernel checks only its
    /// record, and reads no agent's goal.
    pub launcher_read: Option<crate::agents::definition::LauncherRead>,
    /// Additional local diagnostics for `doctor.all`, in host order within each position.
    pub doctor_checks: &'static [crate::doctor::HostCheck],
    /// The host's formatted version for the binary check. Defaults to the build version.
    pub doctor_version: Option<&'static str>,
    /// Host settings for doctor diagnostics. Trusted-caller admission uses its
    /// own configuration and is independent of these diagnostic inputs.
    pub doctor_environment: crate::doctor::DoctorEnvironment,
    /// The launcher's operations, which the host dispatches beside the
    /// kernel's ([`crate::OPS`]): a skill's body may name their commands
    /// (`skills validate`). Empty (the default) for a host with no
    /// launcher.
    pub launcher_ops: &'static [crate::OpSpec],
}

impl Default for Options {
    fn default() -> Self {
        Self {
            lease_ttl_ms: mdkg_coord_sqlite::DEFAULT_TTL_MS,
            build: mdkg_session::builds::Build {
                version: VERSION.into(),
                commit: "unknown".into(),
                dirty: None,
                built: "unknown".into(),
            },
            merge_driver: None,
            clock: mdkg_format::time::now_ms,
            wake_safety_poll: None,
            launcher_definition: None,
            launcher_read: None,
            doctor_checks: &[],
            doctor_version: None,
            doctor_environment: Default::default(),
            launcher_ops: &[],
        }
    }
}

/// The kernel, long-lived in its host and shared by its threads.
#[derive(Debug)]
pub struct Kernel {
    lease_ttl_ms: u64,
    host: Arc<Host>,
}

/// What the kernel reads once about the program that links it, for the
/// trusted-callers rule: never from the host's
/// options.
#[derive(Debug, Clone)]
pub(crate) struct Host {
    /// This program, canonicalized; `None` when it can't be found.
    pub(crate) exe: Option<PathBuf>,
    /// The user config, found from this process's environment as every
    /// command finds it, or why it can't be.
    pub(crate) user_config: Result<Option<PathBuf>, String>,
    /// The program's build ([`Options::build`]).
    pub(crate) build: mdkg_session::builds::Build,
    /// The merge driver's program ([`Options::merge_driver`]).
    pub(crate) merge_driver: Option<PathBuf>,
    /// The clock calls read time from ([`Options::clock`]).
    pub(crate) clock: fn() -> u64,
    /// The doorbell's safety interval ([`Options::wake_safety_poll`]).
    pub(crate) wake_safety_poll: Option<std::time::Duration>,
    /// The launcher's definition check ([`Options::launcher_definition`]).
    pub(crate) launcher_definition: Option<crate::agents::definition::LauncherCheck>,
    /// The launcher's read of a committed definition ([`Options::launcher_read`]).
    pub(crate) launcher_read: Option<crate::agents::definition::LauncherRead>,
    pub(crate) doctor_checks: &'static [crate::doctor::HostCheck],
    pub(crate) doctor_version: Option<&'static str>,
    pub(crate) doctor_environment: crate::doctor::DoctorEnvironment,
    /// The launcher's operations ([`Options::launcher_ops`]).
    pub(crate) launcher_ops: &'static [crate::OpSpec],
}

impl Kernel {
    /// The kernel. It reads this program's path and the user config's
    /// location from the process now; the trusted-callers list itself is
    /// read on each call for another process.
    pub fn new(options: Options) -> Self {
        let exe = std::env::current_exe().and_then(std::fs::canonicalize).ok();
        let host = Host {
            exe,
            user_config: mdkg_session::caller::user_config(),
            build: options.build.clone(),
            merge_driver: options.merge_driver.clone(),
            clock: options.clock,
            wake_safety_poll: options.wake_safety_poll,
            launcher_definition: options.launcher_definition,
            launcher_read: options.launcher_read,
            doctor_checks: options.doctor_checks,
            doctor_version: options.doctor_version,
            doctor_environment: options.doctor_environment.clone(),
            launcher_ops: options.launcher_ops,
        };
        Self {
            lease_ttl_ms: options.lease_ttl_ms,
            host: Arc::new(host),
        }
    }

    /// Open another repository on the same local host, retaining the caller's
    /// trust policy, clock and hooks across a multi-repository operation.
    pub(crate) fn related(call: &crate::Call) -> Self {
        Self {
            lease_ttl_ms: call.clock().lease_ttl_ms,
            host: Arc::new(call.host().clone()),
        }
    }

    /// The graph whose root is exactly `root`: the top folder of a checkout
    /// (a repository or a worktree of one) holding `.mdkg/config.json`, or
    /// of a checkout of a clone in graph-ref mode (`mdkg.graph.ref` set),
    /// whose graph is the graph ref and whose checkout holds none
    /// ([`Mode::Ref`]). Nothing searches above `root` or across graphs.
    /// The store's versions are checked before anything opens it for
    /// writing ([`OpenOptions`]). An ordinary local access failure
    /// doesn't stop opening: a call that meets one runs only operations
    /// the registry marks as having an authority leg. Version and
    /// recovery refusals still stop opening here. Each call checks the
    /// store again ([`Graph::call`]), so a handle kept across calls
    /// follows the store as a new open would; only an interface's first
    /// call, built right after the open, takes what the open found
    /// ([`crate::CallInputs::after_open`]).
    ///
    /// A graph folder that no git repository holds at all opens as a graph
    /// with no store, as `init` makes one there: its reads work, and
    /// anything that needs the coordinator store is `io.git_failed`. A graph
    /// in a folder inside a checkout
    /// (`repo/sub/.mdkg`) opens with that folder as its root, reading its
    /// own config and agents, and with the checkout's store and top
    /// ([`Graph::top`]) for the turn checks. A folder inside a checkout
    /// that holds no graph is refused: nothing searches upward for one.
    pub fn open(&self, root: &Path, options: OpenOptions) -> Result<Graph, GraphError> {
        self.open_with(root, options, &crate::CallInputs::default())
    }

    /// Open with the interface's explicit request inputs, using the same
    /// scope the resulting call installs around its operation.
    pub fn open_with(
        &self,
        root: &Path,
        options: OpenOptions,
        inputs: &crate::CallInputs,
    ) -> Result<Graph, GraphError> {
        inputs.scope(|| self.open_scoped(root, options, StoreOpening::Checked, false))
    }

    /// Open for an operation's declared store preflight. Snapshot opening
    /// leaves the call's real write switch intact, so a read can still try
    /// its existing zero-wait observation unless the caller forbids writes.
    /// A report never upgrades its store ([`OpenOptions::for_op`]).
    pub fn open_for(
        &self,
        root: &Path,
        options: OpenOptions,
        op: &mdkg_ops::OpSpec,
        inputs: &crate::CallInputs,
    ) -> Result<Graph, GraphError> {
        // A read-only graph opened for a report (a read with an authority
        // leg: `show`, `list`, `search`, `goal current`) skips a store it
        // can't read without writing, instead of refusing it
        // ([`GraphState::check_store`]).
        let skips = options.read_only && op.authority_leg && op.kind == mdkg_ops::Kind::Read;
        let options = options.for_op(op);
        inputs.scope(|| self.open_scoped(root, options, op.store_opening, skips))
    }

    /// [`Kernel::at`] for `op`, a folder operation: a report never upgrades
    /// a store there either ([`OpenOptions::for_op`]).
    pub fn at_for(
        &self,
        folder: &Path,
        options: OpenOptions,
        op: &mdkg_ops::OpSpec,
    ) -> Result<Folder, GraphError> {
        self.at(folder, options.for_op(op))
    }

    fn open_scoped(
        &self,
        root: &Path,
        options: OpenOptions,
        store_opening: StoreOpening,
        skips_unreadable: bool,
    ) -> Result<Graph, GraphError> {
        let missing = |why: String| {
            GraphError::usage(Code::ConfigMissing, why)
                .with_hint("open the graph by its root: the folder holding .mdkg/ and .git")
        };
        let root =
            std::fs::canonicalize(root).map_err(|e| missing(format!("{}: {e}", root.display())))?;
        let not_top = || {
            missing(format!(
                "{} isn't the top folder of a git checkout",
                root.display()
            ))
        };
        let has_config = root.join(".mdkg").join("config.json").is_file();
        // With `.git` here, discovery stops at `root` and never walks up;
        // without it, it walks up only to tell a folder no repository
        // holds (a graph with no store) from one below a checkout's top.
        let has_git = std::fs::symlink_metadata(root.join(".git")).is_ok();
        let repo = mdkg_format::settings::git::discover(&root).map_err(missing)?;
        let mut common = None;
        let (mode, store, top) = match repo {
            Some(repo) if has_git && repo.top == root => {
                let store = Some(mdkg_coord_sqlite::git::store_in(&repo.common));
                // The clone's graph ref, else the checkout's own graph: in
                // ref mode the graph is committed on the ref.
                // Whether it's set is read from the common config alone,
                // with no git process and no environment read: binding the
                // graph ref, which a graph read needs, checks the rest.
                let names_ref = || {
                    mdkg_git::own_config_value(&repo.common, "mdkg.graph.ref").map_err(|e| {
                        GraphError::usage(
                            Code::ConfigMissing,
                            format!("can't read the graph-ref settings: {e}"),
                        )
                    })
                };
                // A clone that names a graph ref reads the ref, whatever
                // this checkout's `.mdkg` holds: a copy left there is
                // stale, never the graph.
                if names_ref()?.is_some() {
                    common = Some(repo.common.clone());
                    (Mode::Ref, store, root.clone())
                } else if has_config {
                    (Mode::Checkout, store, root.clone())
                } else if untrusted_graph_checkout(&root) {
                    // The graph checkout itself, needing repair, its config
                    // gone from disk with the rest of its files untrusted:
                    // opened so its status reads still answer without that
                    // config. Writes stay refused by the write gate.
                    (Mode::Checkout, store, root.clone())
                } else {
                    return Err(missing(format!(
                        "no .mdkg/config.json at {}, and its clone sets no mdkg.graph.ref",
                        root.display()
                    )));
                }
            }
            // A graph in a folder inside a checkout: its own root, the
            // checkout's store and top.
            Some(repo) if !has_git && has_config => {
                let top = std::fs::canonicalize(&repo.top)
                    .map_err(|e| missing(format!("{}: {e}", repo.top.display())))?;
                let store = Some(mdkg_coord_sqlite::git::store_in(&repo.common));
                (Mode::Checkout, store, top)
            }
            None if !has_git && has_config => (Mode::Checkout, None, root.clone()),
            None if !has_git => {
                return Err(missing(format!(
                    "no .mdkg/config.json at {}",
                    root.display()
                )));
            }
            _ => return Err(not_top()),
        };
        let mut state = GraphState {
            mode,
            root,
            top,
            store,
            common,
            options,
            store_opening,
            skips_unreadable,
            lease_ttl_ms: self.lease_ttl_ms,
            switch: Arc::new(Switch::new(options)),
            files: OnceLock::new(),
            tip: Mutex::new(None),
            bound_tips: Mutex::default(),
            checked: Mutex::new(None),
            snapshot: Mutex::new(None),
            ref_context: Mutex::default(),
            opened_store: Mutex::new(None),
            open_notices: Mutex::default(),
        };
        // A store this build doesn't read (a newer one, or an older one it
        // may not upgrade) is refused here. A damaged or unreadable one is
        // not: each operation that opens the store meets that failure, and
        // a graph read warns that it skipped the coordinator, as the CLI's
        // reads do.
        if state.store.is_some() {
            // An unreachable store is kept for an interface's first call,
            // whose operations with an authority leg still run
            // ([`GraphState::store_failure`]); a damaged one doesn't
            // refuse the open ([`GraphState::check_store`]).
            let failure = state.check_store()?;
            *state
                .opened_store
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner) = Some(failure);
        }
        Ok(Graph {
            state: Arc::new(state),
            host: Arc::clone(&self.host),
        })
    }

    /// A folder, for an operation that runs where there's no graph yet or
    /// a broken one ([`mdkg_ops::Scope::Folder`]: `config show`, `doctor
    /// --only store`). Nothing is opened, checked or canonicalized: a
    /// missing folder, a file, or a folder no repository holds is the
    /// operation's own answer. Only an empty path is refused. Each
    /// operation in it runs in a [`crate::Call`] built by
    /// [`Folder::call`]; `options` hold for its store reads as for a
    /// graph's.
    pub fn at(&self, folder: &Path, options: OpenOptions) -> Result<Folder, GraphError> {
        if folder.as_os_str().is_empty() {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "a folder call names no folder",
            ));
        }
        Ok(Folder {
            state: Arc::new(FolderState {
                folder: folder.to_path_buf(),
                options,
                lease_ttl_ms: self.lease_ttl_ms,
                switch: Arc::new(Switch::new(options)),
            }),
            host: Arc::clone(&self.host),
        })
    }
}

/// Whether `root` is its repository's graph checkout, needing repair in a
/// way that leaves its config untrusted
/// (`mdkg_session::install::worktree::RepairStatus::untrusted_config`). Read
/// only when `root` holds no config and names no graph ref, which would
/// otherwise refuse the open.
fn untrusted_graph_checkout(root: &Path) -> bool {
    mdkg_session::install::worktree::repair_status(root)
        .ok()
        .flatten()
        .is_some_and(|state| state.config_unread_in(Some(root)).is_some())
}

/// A folder an operation runs in with no graph opened ([`Kernel::at`]).
/// Each operation in it runs in a [`crate::Call`] built by
/// [`Folder::call`].
#[derive(Debug)]
pub struct Folder {
    pub(crate) state: Arc<FolderState>,
    pub(crate) host: Arc<Host>,
}

impl Folder {
    /// The folder, as named.
    pub fn path(&self) -> &Path {
        &self.state.folder
    }
}

/// What a folder is, shared by it and every call in it.
#[derive(Debug)]
pub(crate) struct FolderState {
    pub(crate) folder: PathBuf,
    pub(crate) options: OpenOptions,
    pub(crate) lease_ttl_ms: u64,
    pub(crate) switch: Arc<Switch>,
}

/// The store switches a graph or folder holds for its calls: its write
/// switch ([`OpenOptions::read_only`]) and its upgrade policy
/// ([`OpenOptions::upgrade`]), and the side files its strict reads saw
/// appear, on any thread, until a call reports them.
#[derive(Debug)]
pub(crate) struct Switch {
    read_only: bool,
    upgrade: Upgrade,
    side_files: Mutex<Vec<SideFileCreated>>,
}

impl Switch {
    fn new(options: OpenOptions) -> Self {
        Self {
            read_only: options.read_only,
            upgrade: options.upgrade,
            side_files: Mutex::default(),
        }
    }

    /// Runs `f` under the graph's upgrade policy on this thread, so every
    /// store open it makes that names no policy of its own follows the
    /// graph's options, never this process's
    /// ([`mdkg_coord_sqlite::with_store_upgrade`]; REPOOPENPOLICY), and
    /// with store writes forbidden when the switch is read-only. The side
    /// files its strict reads saw appear are kept for the next call.
    pub(crate) fn guarded<T>(&self, f: impl FnOnce() -> T) -> T {
        mdkg_coord_sqlite::with_store_upgrade(self.upgrade, || self.writes_guarded(f))
    }

    /// [`Switch::guarded`]'s write switch: `f` with store writes forbidden
    /// on this thread when the switch is read-only.
    fn writes_guarded<T>(&self, f: impl FnOnce() -> T) -> T {
        if self.read_only {
            self.without_writes(f)
        } else {
            f()
        }
    }

    /// A strict read requested by an operation even on a writable graph.
    pub(crate) fn without_writes<T>(&self, f: impl FnOnce() -> T) -> T {
        let (value, created) = mdkg_coord_sqlite::without_store_writes(f);
        if !created.is_empty() {
            let mut side_files = self
                .side_files
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for file in created {
                if !side_files.contains(&file) {
                    side_files.push(file);
                }
            }
        }
        value
    }

    /// Whether store writes are forbidden.
    pub(crate) fn read_only(&self) -> bool {
        self.read_only
    }

    /// The side files the reads saw appear, taken.
    pub(crate) fn take_side_files(&self) -> Vec<SideFileCreated> {
        std::mem::take(
            &mut *self
                .side_files
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }
}

/// How a graph is opened: the store switches a CLI process sets once, per
/// graph here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenOptions {
    upgrade: Upgrade,
    pub(crate) read_only: bool,
    /// Opened for a report ([`OpenOptions::for_op`]).
    report: Option<&'static str>,
}

impl OpenOptions {
    /// A report ([`reports`]) never upgrades a store, whatever the host allows.
    /// Every store open its call makes refuses an upgrade (the host's
    /// switch keeping its cause), and an older store is refused unchanged
    /// as a read refuses it, naming a writing command
    /// ([`StoreError::ReadUpgradeRequired`]), before any of the call's own
    /// checks run. A writer keeps the host's policy.
    pub(crate) fn for_op(mut self, op: &mdkg_ops::OpSpec) -> Self {
        if reports(op) {
            self.report = Some(op.name);
            if self.upgrade != Upgrade::Held {
                self.upgrade = Upgrade::Refuse;
            }
        }
        self
    }

    /// A report's refusal of an upgrade ([`OpenOptions::for_op`]): the
    /// read's own, whatever its policy's cause; any other error as it is.
    fn refusal(self, e: StoreError) -> StoreError {
        match e {
            StoreError::UpgradeRefused { from, to }
            | StoreError::UpgradeHeld { from, to }
            | StoreError::UpgradeManaged { from, to }
                if self.report.is_some() =>
            {
                StoreError::ReadUpgradeRequired { from, to }
            }
            e => e,
        }
    }

    /// Whether a graph opened with these options is read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Upgrade an older coordinator store (copying it first) instead of
    /// refusing it with `coord.store_upgrade_needed`: a host's own choice,
    /// [`OpenOptions::upgrade`] with [`Upgrade::Allow`] or
    /// [`Upgrade::Refuse`]. A linked host never upgrades one by default; a
    /// host passing `true` itself (its own
    /// activation) upgrades whatever `MDKG_REFUSE_STORE_UPGRADE` says.
    pub fn allow_store_upgrade(self, allow: bool) -> Self {
        self.upgrade(if allow {
            Upgrade::Allow
        } else {
            Upgrade::Refuse
        })
    }

    /// Open the coordinator store under `upgrade`, as an interface passes
    /// its process's policy ([`Upgrade::for_this_process`]) with its cause:
    /// [`Upgrade::Held`], the host's `MDKG_REFUSE_STORE_UPGRADE`, refuses
    /// an older store with `store.upgrade_refused`, naming the host's
    /// activation; [`Upgrade::Refuse`] with `coord.store_upgrade_needed`.
    /// It holds for every store open the graph's calls make, the graph's
    /// own and any an operation makes on its way (a repository's store for
    /// a lease, a record's copy or publish), never this process's policy
    /// (REPOOPENPOLICY).
    pub fn upgrade(mut self, upgrade: Upgrade) -> Self {
        self.upgrade = upgrade;
        self
    }

    /// Never write the coordinator store, as the CLI's `--read-only`
    /// doesn't, through the same switch, held for this graph's store work
    /// and its calls: the store is opened for queries only, a write is
    /// refused with `store.read_only`, and a WAL store with both side
    /// files absent reports `store.read_idle_wal`. A single missing side
    /// file gives `store.read_would_create`. A
    /// search reads the derived index as it stands, never syncing it
    /// ([`crate::derived::read_kept`]).
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

/// Where a graph is: its checkout's files, or the clone's graph ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// The graph is the checkout's `.mdkg/`.
    Checkout,
    /// The clone sets `mdkg.graph.ref`: the graph is that ref's committed
    /// tree, and the checkout holds no `.mdkg/` of its own. The root is
    /// the checkout, where the clone's git folder and store are found;
    /// the graph's committed config is read from the ref.
    Ref,
}

/// The versions a coordinator store records.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StoreVersions {
    /// The store's label, such as `5+msg5`; `None` for a store that
    /// doesn't exist yet.
    pub label: Option<String>,
    /// The upgrade opening it for writing would make, `(from, to)`.
    pub upgrade: Option<(String, String)>,
}

/// Where a library call that isn't a registry operation runs (the
/// launcher's mail, the post-commit hook's lease release, a launcher's
/// turn claim): the folder `root`, as its caller names it (a checkout, or
/// a bound graph ref's cache), with `kernel`'s clock and lease length and
/// `options`, the host's. Nothing opens the folder as a graph
/// ([`Kernel::open`]): the call runs under a write switch made from
/// `options`, so the host's read-only switch and upgrade rule hold for it
/// as they hold for an operation's ([`crate::Call::run`]).
#[derive(Debug, Clone, Copy)]
pub struct Library<'a> {
    pub kernel: &'a Kernel,
    pub root: &'a Path,
    pub options: OpenOptions,
}

impl Library<'_> {
    /// Refuses a write when the host's options are read-only, before
    /// anything is opened: `what` names the write.
    pub(crate) fn writable(&self, what: &str) -> Result<(), GraphError> {
        if !self.options.read_only {
            return Ok(());
        }
        Err(GraphError::usage(
            Code::StoreReadOnly,
            format!("{what}, and the graph is open read-only; nothing was written"),
        )
        .with_hint("run it on a graph opened for writes"))
    }

    /// Runs `f` under a write switch made from the host's options.
    pub(crate) fn guarded<T>(
        &self,
        f: impl FnOnce(&Self) -> Result<T, GraphError>,
    ) -> Result<T, GraphError> {
        Switch::new(self.options).guarded(|| f(self))
    }

    /// The folder the call names.
    pub(crate) fn root(&self) -> &Path {
        self.root
    }

    /// The host's clock now ([`Options::clock`]).
    pub(crate) fn now_ms(&self) -> u64 {
        (self.kernel.host.clock)()
    }

    /// The lease length the host's stores are created with.
    pub(crate) fn lease_ttl_ms(&self) -> u64 {
        self.kernel.lease_ttl_ms
    }
}

/// One graph, opened by its exact root. Each operation on it runs in a
/// [`crate::Call`] built by [`Graph::call`].
#[derive(Debug)]
pub struct Graph {
    pub(crate) state: Arc<GraphState>,
    pub(crate) host: Arc<Host>,
}

impl Graph {
    /// The graph's root, as opened (its real path).
    pub fn root(&self) -> &Path {
        &self.state.root
    }

    /// The top folder of the checkout the graph is in, where its turn and
    /// worktree checks look: the root itself, except for a graph in a
    /// folder inside a checkout, and for a graph no repository holds.
    pub fn top(&self) -> &Path {
        &self.state.top
    }

    /// Whether the graph is its checkout's or the clone's graph ref.
    pub fn mode(&self) -> Mode {
        self.state.mode
    }

    /// Whether the graph was opened read-only ([`OpenOptions::read_only`]).
    pub fn read_only(&self) -> bool {
        self.state.options.read_only
    }

    /// The store's recorded versions, read without opening it for writing.
    /// A store this build doesn't read is `coord.store_too_new`. A store
    /// that needs no upgrade is also checked as a read-only open checks it,
    /// and refused as that open refuses it: replaced while it opened, mail
    /// tables at another version, or a bad ttl.
    pub fn store_versions(&self) -> Result<StoreVersions, GraphError> {
        self.state.store_versions()
    }

    /// Binds a graph-ref graph's files: `files` is the folder its calls
    /// read the graph from ([`crate::Call::files`]), the graph ref's tree
    /// as the interface's binding brought it to the tip (the graph cache).
    /// Set once per opened graph. Refused on a checkout's graph, whose
    /// files are its root, and when `files` holds no `.mdkg/config.json`.
    pub fn bind_files(&self, files: &Path) -> Result<(), GraphError> {
        self.state.bind_files(files)
    }

    /// Binds a graph-ref graph's files to the graph cache when the cache
    /// is already at the graph ref's tip, found with no git process and no
    /// environment read (`mdkg_graph::cache::Cache::current`): a
    /// long-lived server's steady state. The shared graph lock is held
    /// until the returned [`FilesLock`] drops, so the files can't change
    /// under the call that reads them. `None`, with nothing bound, on a
    /// checkout's graph or when the cache is stale. For a report,
    /// [`Graph::bind_call_files`] can read a private copy in that case.
    pub fn bind_current_files(&self) -> Result<Option<FilesLock>, GraphError> {
        self.bind_current_files_with(&crate::CallInputs::default())
    }

    /// The same binding with inputs captured by the calling interface.
    pub fn bind_current_files_with(
        &self,
        inputs: &crate::CallInputs,
    ) -> Result<Option<FilesLock>, GraphError> {
        inputs.scope(|| self.state.bind_current_files())
    }

    /// Bind graph files for a call. Reports read the committed tip through
    /// a current cache or a private copy. Writers can refresh the cache.
    /// Keep the returned guard until the call finishes reading its files.
    pub fn bind_call_files(
        &self,
        inputs: &crate::CallInputs,
        transport: mdkg_ops::Transport,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Option<FilesLock>, GraphError> {
        let binding = inputs.scope(|| {
            self.state
                .guarded(|| self.state.call_files(inputs, transport, notices))
        })?;
        self.state.use_binding(binding.as_ref())?;
        Ok(binding)
    }

    /// Non-writing counterpart to [`Graph::bind_call_files`] for preview,
    /// check, and dry-run requests across every transport (CLI, HTTP, MCP):
    /// binds a current cache read-only or materializes the committed tip into
    /// a temporary folder owned by the returned [`FilesLock`]. Never replays
    /// pending graph intents, refreshes the clone's cache, or creates locks.
    pub fn bind_call_files_non_writing(
        &self,
        inputs: &crate::CallInputs,
        transport: mdkg_ops::Transport,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Option<FilesLock>, GraphError> {
        let binding = inputs.scope(|| {
            self.state
                .guarded(|| self.state.call_files_non_writing(transport, notices))
        })?;
        self.state.use_binding(binding.as_ref())?;
        Ok(binding)
    }

    /// Binds a graph-ref graph's files for a read at the graph ref's
    /// current tip that writes nothing (LINKEDTIPREAD), the one read-only
    /// binding the CLI's `--read-only` makes too
    /// ([`crate::record::publish::read_only_files`]):
    /// - the graph cache, when it's current at the tip, as
    ///   [`Graph::bind_current_files`] binds it, under the shared graph
    ///   lock taken read-only on the lock file a writer made;
    /// - otherwise (a cache behind the tip or absent, an intent or write
    ///   session pending, a writer holding the graph) the tip itself, read
    ///   from its committed tree in process (with the clone's local work,
    ///   under `work.committed: none`, as it is now): the next call built
    ///   on this thread while the returned [`FilesLock`] is held reads the
    ///   graph there. Only an operation [`reads_at_tip`] names (`node.list`,
    ///   `node.show`, `context.show`) reads a tip; any other graph-file read refuses with
    ///   `api.unsupported`.
    ///
    /// Either way nothing is written: no cache refresh, intent replay,
    /// publish, lock file or folder, and no git process starts unless the
    /// graph ref is a reftable. It never waits. `None`, with nothing
    /// bound, on a checkout's graph.
    pub fn bind_tip_files(&self) -> Result<Option<FilesLock>, GraphError> {
        self.bind_tip_files_with(&crate::CallInputs::default())
    }

    /// [`Graph::bind_tip_files`] with inputs captured by the calling
    /// interface.
    pub fn bind_tip_files_with(
        &self,
        inputs: &crate::CallInputs,
    ) -> Result<Option<FilesLock>, GraphError> {
        inputs.scope(|| self.state.bind_tip_files())
    }
}

/// Whether an operation and its JSON request represent a non-writing preview,
/// check, or read-only call whose graph-ref binding must not replay pending
/// intents, refresh the cache, or create lock files on any transport.
///
/// Decodes each conditional flag through the exact serde decoder its handler
/// uses so HTTP query strings, MCP payloads, and CLI requests never disagree
/// with the handler about write intent.
pub fn request_is_non_writing(op: &str, body: &serde_json::Value) -> bool {
    #[derive(serde::Deserialize)]
    struct BatchDry {
        #[serde(default, deserialize_with = "crate::record::batch::switch")]
        dry: bool,
    }
    #[derive(serde::Deserialize)]
    struct OpDryRun {
        #[serde(default, deserialize_with = "crate::op::flag")]
        dry_run: bool,
    }
    #[derive(serde::Deserialize)]
    struct BoolDryRun {
        #[serde(default)]
        dry_run: bool,
    }
    #[derive(serde::Deserialize)]
    struct OpCheck {
        #[serde(default, deserialize_with = "crate::op::flag")]
        check: bool,
    }
    #[derive(serde::Deserialize)]
    struct OpNoMark {
        #[serde(default, deserialize_with = "crate::op::flag")]
        no_mark: bool,
    }
    #[derive(serde::Deserialize)]
    struct InboxNoMark {
        #[serde(default, deserialize_with = "crate::op::flag")]
        no_mark: bool,
        #[serde(default, deserialize_with = "crate::op::list")]
        mark_shown: Vec<String>,
    }
    #[derive(serde::Deserialize)]
    struct WaitNoMark {
        #[serde(default, deserialize_with = "crate::op::flag")]
        no_mark: bool,
        #[serde(default)]
        watch: Option<String>,
    }
    match op {
        "graph.validate"
        | "graph.conflicts"
        | "skills.list"
        | "skills.show"
        | "skills.validate"
        | "config.show"
        | "config.metadata"
        | "context.show"
        | "msg.pending"
        | "msg.answered"
        | "msg.digest"
        | "msg.decisions"
        | "msg.health"
        | "msg.stats"
        | "msg.list"
        | "lease.stats"
        | "entry.gate_many"
        | "entry.landing_order" => true,
        // If a conditional flag fails to decode (for example `dry: "TRUE"`),
        // the handler will reject the request with UsageInvalidArguments before
        // writing; treat it as non-writing here so binding never replays pending
        // intents or acquires a write lock for a malformed preview request.
        "node.batch" => serde_json::from_value::<BatchDry>(body.clone()).map_or(true, |r| r.dry),
        // `FormatRequest::write` is a plain JSON bool (`#[serde(default)]`).
        // Anything other than `true` is either a report-only preview or rejected
        // by request decoding before any write occurs.
        "node.format" => !body
            .get("write")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        "work.localize" => body
            .get("apply")
            .and_then(serde_json::Value::as_str)
            .is_none(),
        "graph.remote_approve" | "config.set" | "config.unset" | "graph.migrate_ref" => {
            serde_json::from_value::<OpDryRun>(body.clone()).map_or(true, |r| r.dry_run)
        }
        // WaveRequest uses switch (trimmed text), with a missing flag defaulting to false.
        "main.wave" => crate::op::switch(&body["dry_run"]).unwrap_or(true),
        "skills.sync" => {
            serde_json::from_value::<BoolDryRun>(body.clone()).map_or(true, |r| r.dry_run)
        }
        "context.render" => {
            serde_json::from_value::<OpCheck>(body.clone()).map_or(true, |r| r.check)
        }
        "msg.inbox" => serde_json::from_value::<InboxNoMark>(body.clone())
            .map_or(true, |r| r.no_mark && r.mark_shown.is_empty()),
        "msg.thread" => {
            serde_json::from_value::<OpNoMark>(body.clone()).map_or(true, |r| r.no_mark)
        }
        // Named `--watch` takes a watch lease in the store; only unnamed
        // `--no-mark` waits are strictly non-writing.
        "msg.wait" => serde_json::from_value::<WaitNoMark>(body.clone()).map_or(true, |r| {
            r.no_mark && r.watch.as_deref().map(str::trim).is_none_or(str::is_empty)
        }),
        _ => false,
    }
}

/// Whether `op` is a report. [`OpenOptions::for_op`] prevents reports from
/// upgrading a store. Reads and streams count as reports except `msg.wait`.
/// Its named watch, `done` and marking waits write under the host's policy.
/// Its only non-writing mode opens the store query-only in its handler.
pub fn reports(op: &mdkg_ops::OpSpec) -> bool {
    matches!(op.kind, mdkg_ops::Kind::Read | mdkg_ops::Kind::Stream) && op.name != "msg.wait"
}

/// Whether `op` reads a graph-ref graph's files at the graph ref's tip
/// when [`Graph::bind_tip_files`] bound the tip itself: the node reads
/// whose handlers read only the graph's config, index and node files
/// (`node.list`, `node.show`). Any other operation needs the cache.
pub fn reads_at_tip(op: &mdkg_ops::OpSpec) -> bool {
    TIP_READS.contains(&op.name)
}

/// The operations [`reads_at_tip`] names.
pub(crate) const TIP_READS: &[&str] = &["node.list", "node.show", "context.show"];

/// The tips [`Graph::bind_tip_files`] bound on a graph, one per thread
/// that bound one, each with the binding's number: a call built on a
/// thread takes that thread's ([`bound_tip`]), so concurrent calls on one
/// kept graph never trade bindings. A binding's [`FilesLock`] removes its
/// own entry when it drops, on whichever thread drops it.
#[derive(Debug, Default)]
pub(crate) struct BoundTips {
    next: u64,
    by_thread: Vec<(std::thread::ThreadId, u64, Arc<crate::graph_ref::TipFiles>)>,
}

impl BoundTips {
    /// Binds `tip` for this thread, replacing what it had: its number.
    fn bind(&mut self, tip: Arc<crate::graph_ref::TipFiles>) -> u64 {
        let thread = std::thread::current().id();
        self.next += 1;
        self.by_thread.retain(|(t, ..)| *t != thread);
        self.by_thread.push((thread, self.next, tip));
        self.next
    }

    /// Ends this thread's tip binding, if it has one.
    fn unbind_this_thread(&mut self) {
        let thread = std::thread::current().id();
        self.by_thread.retain(|(t, ..)| *t != thread);
    }

    /// Ends binding `number` on `thread`, unless a newer one replaced it.
    fn unbind(&mut self, thread: std::thread::ThreadId, number: u64) {
        self.by_thread
            .retain(|(t, n, _)| !(*t == thread && *n == number));
    }
}

/// The tip bound on this thread for `state`, if any.
pub(crate) fn bound_tip(state: &GraphState) -> Option<Arc<crate::graph_ref::TipFiles>> {
    let thread = std::thread::current().id();
    state
        .bound_tips
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .by_thread
        .iter()
        .find(|(t, ..)| *t == thread)
        .map(|(.., tip)| Arc::clone(tip))
}

impl GraphState {
    /// [`Graph::bind_files`], on the state every call on the graph shares.
    pub(crate) fn bind_files(&self, files: &Path) -> Result<(), GraphError> {
        let refused = |why: String| GraphError::usage(Code::UsageInvalidArguments, why);
        if self.mode != Mode::Ref {
            return Err(refused(format!(
                "{} is a checkout's graph: its files are its root",
                self.root.display()
            )));
        }
        let files = std::fs::canonicalize(files)
            .map_err(|e| refused(format!("{}: {e}", files.display())))?;
        if !files.join(".mdkg").join("config.json").is_file() {
            return Err(refused(format!(
                "no .mdkg/config.json in the graph files at {}",
                files.display()
            )));
        }
        let bound = self.files.get_or_init(|| files.clone());
        if *bound != files {
            return Err(refused(format!(
                "the graph's files are already bound to {}",
                bound.display()
            )));
        }
        if let Some(mode) = crate::leases::graph::for_root(&files) {
            *self
                .ref_context
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(mode);
        }
        Ok(())
    }

    /// [`Graph::bind_current_files`], on the state every call on the graph
    /// shares: a call binds through it when its interface bound nothing
    /// ([`crate::Call::ref_context`]).
    ///
    /// A read-only graph's binding writes nothing: the shared lock only on
    /// a lock file a writer made, opened read-only, and no folder made or
    /// re-moded ([`mdkg_graph::cache::Cache::current_read_only`]).
    pub(crate) fn bind_current_files(&self) -> Result<Option<FilesLock>, GraphError> {
        let binding = self.current_cache()?;
        self.use_binding(binding.as_ref())?;
        Ok(binding)
    }

    fn current_cache(&self) -> Result<Option<FilesLock>, GraphError> {
        let Some(common) = self.common.as_deref() else {
            return Ok(None);
        };
        let current = if self.options.read_only || self.options.report.is_some() {
            mdkg_graph::cache::Cache::current_read_only(common)
        } else {
            mdkg_graph::cache::Cache::current(common)
        };
        let Some(current) = current else {
            return Ok(None);
        };
        let (mode, lock) = crate::leases::graph::RefMode::from_current(&self.top, current)?;
        Ok(Some(FilesLock::cache(mode, Some(lock))))
    }

    /// The cache for one call. The guard can also be used directly by a
    /// stream opener, without setting a binding on its shared graph handle.
    /// The caller scopes this with its explicit inputs.
    pub(crate) fn call_files(
        &self,
        inputs: &crate::CallInputs,
        transport: mdkg_ops::Transport,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Option<FilesLock>, GraphError> {
        use crate::record::publish::{self, Effects};

        if self.mode != Mode::Ref {
            return Ok(None);
        }
        if self.options.report.is_some() {
            return self.call_files_non_writing(transport, notices);
        }
        // A writer that opens its store in the handler skipped the check
        // at graph open. Binding can create files before that handler runs.
        if !self.options.read_only && self.store_opening == StoreOpening::Handler {
            crate::store::preflight_upgrade_at(self.store()?, &self.root)?;
        }
        if let Some(binding) = self.current_cache()? {
            return Ok(Some(binding));
        }
        // A folder registration refusal names only repository records,
        // so all callers get the full diagnostic.
        if crate::config::root_folder_unsupported(&self.top) {
            crate::config::check_ref_root_folder(&self.top)?;
        }
        if self.options.read_only {
            return Ok(None);
        }
        let mut effects = Effects {
            fault: &|step| inputs.fault(step),
            notices: Vec::new(),
            lease_ttl_ms: inputs
                .clock
                .map_or(self.lease_ttl_ms, |clock| clock.lease_ttl_ms),
            requests: Default::default(),
            clock: &|| {
                inputs
                    .clock
                    .map_or_else(mdkg_format::time::now_ms, |clock| clock.now_ms)
            },
            session: inputs.env.session.clone(),
        };
        let mode = (|| {
            let repo = crate::leases::repo::Repo::open(
                &self.root,
                inputs.git_config_files.as_deref(),
                None,
            )?;
            publish::bind(
                &repo.top,
                &self.root,
                false,
                &publish::writer_lock,
                None,
                &mut effects,
                Some(inputs),
            )
        })();
        notices.append(&mut effects.notices);
        let mode = mode.map_err(|error| {
            if matches!(
                transport,
                mdkg_ops::Transport::Mcp | mdkg_ops::Transport::Http | mdkg_ops::Transport::Remote
            ) {
                let diagnostic = Diagnostic::error(
                    error.diagnostic.code,
                    "the graph ref couldn't be bound for this read",
                )
                .with_hint(format!(
                    "run `{} status` in the checkout to see why",
                    mdkg_format::program::BIN
                ));
                GraphError::new(error.kind, diagnostic)
            } else {
                error
            }
        })?;
        let mode = mode.ok_or_else(|| {
            GraphError::usage(
                Code::ConfigMissing,
                format!("{} names no graph ref to bind", self.root.display()),
            )
        })?;
        Ok(Some(FilesLock::cache(mode, None)))
    }

    pub(crate) fn call_files_non_writing(
        &self,
        transport: mdkg_ops::Transport,
        notices: &mut Vec<Diagnostic>,
    ) -> Result<Option<FilesLock>, GraphError> {
        use crate::leases::graph::{RefMode, from_write};
        use crate::record::publish::{self, ReadOnlyFiles};
        use mdkg_format::program::BIN;
        use mdkg_graph::cache::Cache;

        if self.mode != Mode::Ref {
            return Ok(None);
        }
        if crate::config::root_folder_unsupported(&self.top) {
            crate::config::check_ref_root_folder(&self.top)?;
        }
        let Some(common) = self.common.as_deref() else {
            return Ok(None);
        };
        let map_err = |error: GraphError| {
            if matches!(
                transport,
                mdkg_ops::Transport::Mcp | mdkg_ops::Transport::Http | mdkg_ops::Transport::Remote
            ) {
                let diagnostic = Diagnostic::error(
                    error.diagnostic.code,
                    "the graph ref couldn't be bound for this read",
                )
                .with_hint(format!("run `{} status` in the checkout to see why", BIN));
                GraphError::new(error.kind, diagnostic)
            } else {
                error
            }
        };
        let (resolved, pending) =
            match publish::read_only_files(&self.top, common).map_err(map_err)? {
                None => return Ok(None),
                Some(ReadOnlyFiles::Cache { mode, lock }) => {
                    return Ok(Some(FilesLock::cache(mode, Some(lock))));
                }
                Some(ReadOnlyFiles::Tip {
                    resolved, pending, ..
                }) => (resolved, pending),
            };
        if pending > 0 {
            if self.options.read_only || mdkg_coord_sqlite::store_writes_forbidden() {
                notices.push(
                    Diagnostic::warning(
                        Code::StoreReadOnly,
                        format!(
                            "{pending} graph write intent(s) await replay; --read-only left them \
                             pending, so the graph ref may not hold the latest write yet"
                        ),
                    )
                    .with_hint(format!(
                        "a command without --read-only ({} renew, say) brings the graph cache up to date",
                        BIN
                    )),
                );
            } else {
                notices.push(
                    Diagnostic::warning(
                        Code::GraphIntents,
                        format!(
                            "{pending} graph write intent(s) await replay. The graph ref may not \
                             hold the latest write yet"
                        ),
                    )
                    .with_hint(format!(
                        "run a writing graph command (or `{} graph sync`) to replay pending writes",
                        BIN
                    )),
                );
            }
        }
        let publish::Resolved {
            graph,
            top,
            tip,
            paths,
            graph_id,
            ..
        } = *resolved;
        let folder = crate::leases::bind::materialized_folder(&std::env::temp_dir());
        // `Cache::materialize` owns cleanup if it created `folder` and failed
        // while populating blobs; an exclusive-create collision returns Err
        // without touching any pre-existing entry.
        let cache = Cache::open_read_only(&top)
            .and_then(|c| c.materialize(&tip, &paths, &folder))
            .map_err(|e| map_err(from_write(e)))?;
        let mode = Arc::new(RefMode {
            graph,
            checkout: top,
            cache,
            paths,
            graph_id,
            commit: Mutex::new(tip),
            shared: Mutex::new(None),
        });
        Ok(Some(FilesLock::materialized(mode, folder)))
    }

    fn use_binding(&self, binding: Option<&FilesLock>) -> Result<(), GraphError> {
        let Some(mode) = binding.and_then(FilesLock::ref_mode) else {
            return Ok(());
        };
        self.bind_files(mode.root())?;
        self.bound_tips
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unbind_this_thread();
        *self
            .ref_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(mode));
        Ok(())
    }

    /// [`Graph::bind_tip_files`], on the state every call on the graph
    /// shares. The tip's files are kept for the next binding at the same
    /// tip while the local work folder is unchanged, so a long-lived host
    /// reads a tip's tree once.
    pub(crate) fn bind_tip_files(self: &Arc<Self>) -> Result<Option<FilesLock>, GraphError> {
        use crate::record::publish::{ReadOnlyFiles, read_only_files};
        let Some(common) = self.common.as_deref() else {
            return Ok(None);
        };
        let resolved = match read_only_files(&self.top, common)? {
            None => return Ok(None),
            Some(ReadOnlyFiles::Cache { mode, lock }) => {
                let binding = FilesLock::cache(mode, Some(lock));
                self.use_binding(Some(&binding))?;
                return Ok(Some(binding));
            }
            Some(ReadOnlyFiles::Tip { resolved, .. }) => resolved,
        };
        let tip = {
            let mut kept = self.tip.lock().unwrap_or_else(PoisonError::into_inner);
            match kept.as_ref() {
                Some(tip) if tip.commit() == resolved.tip && tip.local_work_unchanged() => {
                    Arc::clone(tip)
                }
                _ => {
                    let tip = Arc::new(crate::graph_ref::TipFiles::read(&self.top, &resolved.tip)?);
                    *kept = Some(Arc::clone(&tip));
                    tip
                }
            }
        };
        let number = self
            .bound_tips
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind(tip);
        Ok(Some(FilesLock {
            mode: None,
            tip: Some((Arc::clone(self), std::thread::current().id(), number)),
            materialized: None,
        }))
    }
}

/// What a graph-ref graph's files are read under until it drops: the
/// shared graph lock on the cache, from [`Graph::bind_current_files`] or
/// [`Graph::bind_tip_files`], unless a write session on the call gave it
/// up first for its exclusive lock; or a tip [`Graph::bind_tip_files`]
/// bound for this thread's next call, which needs no lock.
#[derive(Debug)]
pub struct FilesLock {
    mode: Option<Arc<crate::leases::graph::RefMode>>,
    /// The tip binding it ends: the graph, the thread it was bound for
    /// and its number ([`BoundTips`]).
    tip: Option<(Arc<GraphState>, std::thread::ThreadId, u64)>,
    /// A temporary folder materialized for a non-writing bind, removed on drop.
    materialized: Option<PathBuf>,
}

impl FilesLock {
    fn cache(
        mode: Arc<crate::leases::graph::RefMode>,
        lock: Option<mdkg_graph::refwrite::GraphLock>,
    ) -> Self {
        // A write session gives up this shared lock before taking its
        // exclusive one. A catch-up binding has already set it if held.
        if let Some(lock) = lock {
            *mode.shared.lock().unwrap_or_else(PoisonError::into_inner) = Some(lock);
        }
        Self {
            mode: Some(mode),
            tip: None,
            materialized: None,
        }
    }

    fn materialized(mode: Arc<crate::leases::graph::RefMode>, folder: PathBuf) -> Self {
        Self {
            mode: Some(mode),
            tip: None,
            materialized: Some(folder),
        }
    }

    pub(crate) fn ref_mode(&self) -> Option<&Arc<crate::leases::graph::RefMode>> {
        self.mode.as_ref()
    }
}

impl Drop for FilesLock {
    fn drop(&mut self) {
        if let Some(mode) = &self.mode {
            mode.shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        }
        if let Some((state, thread, number)) = &self.tip {
            state
                .bound_tips
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .unbind(*thread, *number);
        }
        if let Some(folder) = self.materialized.take() {
            let _ = mdkg_graph::cache::discard_materialized(&folder);
        }
    }
}

/// What a graph is, shared by the graph and every call on it.
#[derive(Debug)]
pub(crate) struct GraphState {
    pub(crate) mode: Mode,
    pub(crate) root: PathBuf,
    /// The checkout's top folder ([`Graph::top`]).
    pub(crate) top: PathBuf,
    /// The coordinator store's file; `None` for a graph no git repository
    /// holds, which has no store.
    pub(crate) store: Option<PathBuf>,
    /// A graph-ref graph's git common folder, where its graph cache and
    /// lock are found; `None` on a checkout's graph.
    common: Option<PathBuf>,
    pub(crate) options: OpenOptions,
    store_opening: StoreOpening,
    /// Opened read-only for a report ([`Kernel::open_for`]): a store it
    /// can't read without writing is the calls' local failure, not a
    /// refusal of the open.
    skips_unreadable: bool,
    pub(crate) lease_ttl_ms: u64,
    /// The graph's write switch, and the side files its strict reads saw
    /// appear.
    pub(crate) switch: Arc<Switch>,
    /// A graph-ref graph's files, once bound ([`Graph::bind_files`]).
    pub(crate) files: OnceLock<PathBuf>,
    /// The graph ref's tip files the last tip binding read
    /// ([`Graph::bind_tip_files`]), kept for the next at the same tip.
    tip: Mutex<Option<Arc<crate::graph_ref::TipFiles>>>,
    /// The tips bound for calls, by thread ([`Graph::bind_tip_files`]).
    bound_tips: Mutex<BoundTips>,
    /// The store file opening the graph found current, and when, until
    /// the first store open after it takes it ([`GraphState::checked`]).
    checked: Mutex<Option<(CheckedStore, std::time::Instant)>>,
    /// The read-only store a snapshot open's check opened (`None` inside
    /// when there was no store), and when, until the operation's own read
    /// takes it ([`GraphState::take_snapshot`]).
    snapshot: Mutex<Option<(Option<Store>, std::time::Instant)>>,
    /// Ref context supplied by the active file binding. Each lease call
    /// takes a shared snapshot while its interface holds the binding lock.
    pub(crate) ref_context: Mutex<Option<Arc<crate::leases::graph::RefMode>>>,
    /// The ordinary local access failure opening the graph found (`None`
    /// inside when there was none), until the first call takes it
    /// ([`GraphState::store_failure`]). Version and recovery checks
    /// refuse the graph before it is built.
    opened_store: Mutex<Option<Option<GraphError>>>,
    /// What opening the graph did to its store (an upgrade's copy, a
    /// recovery), for the first call's report ([`GraphState::take_open_notices`]):
    /// the open upgraded the store, so no later open sees it happen.
    open_notices: Mutex<Vec<Diagnostic>>,
}

/// How long after opening a graph its store check stands in for the first
/// store open's own upgrade check: about one operation's length, so the
/// window between the two checks stays what it was between that check and
/// the open's write lock.
const CHECK_STANDS: std::time::Duration = std::time::Duration::from_secs(1);

impl GraphState {
    /// Runs `f` under the graph's write switch ([`Switch::guarded`]).
    pub(crate) fn guarded<T>(&self, f: impl FnOnce() -> T) -> T {
        self.switch.guarded(f)
    }

    /// The folder a graph read reads the graph from: the root of a
    /// checkout's graph, and a graph-ref graph's bound files. A graph-ref
    /// graph whose files no interface bound is refused, never read from
    /// its checkout, which holds no graph.
    pub(crate) fn files(&self) -> Result<&Path, GraphError> {
        match self.mode {
            Mode::Checkout => Ok(&self.root),
            Mode::Ref => self.files.get().map(PathBuf::as_path).ok_or_else(|| {
                GraphError::usage(
                    Code::ConfigMissing,
                    format!(
                        "the graph ref's files aren't bound for {}",
                        self.root.display()
                    ),
                )
                .with_hint("an interface binds the graph ref before a graph read runs")
            }),
        }
    }

    /// The coordinator store's file, or the refusal for a graph with no
    /// git repository, as the CLI's coordination commands refuse there.
    pub(crate) fn store(&self) -> Result<&Path, GraphError> {
        self.store.as_deref().ok_or_else(|| {
            GraphError::new(
                ErrorKind::Failure,
                Diagnostic::error(
                    Code::IoGitFailed,
                    format!("{} isn't in a git repository", self.root.display()),
                )
                .with_hint("coordination needs the graph to be inside a git repository"),
            )
        })
    }

    /// The store's versions and its other open checks, on one connection
    /// ([`mdkg_coord_sqlite::check_on_open`]).
    fn store_versions(&self) -> Result<StoreVersions, GraphError> {
        let store = self.store()?;
        self.guarded(|| {
            let found =
                mdkg_coord_sqlite::check_on_open(store).map_err(|e| store_error(e, &self.root))?;
            Ok(StoreVersions {
                label: found.label,
                upgrade: found.upgrade,
            })
        })
    }

    /// The version checks of opening the graph: a newer store
    /// is refused untouched; an older one is refused unless the options
    /// allow the upgrade, which then runs now, through the store's own
    /// copy-first upgrade. A current store is opened once, read-only, for
    /// all of them, the mail tables' version included. A writable checked
    /// open can recover a hot rollback journal, including for observing
    /// `status`. It checks versions on a recovered copy first. A read-only
    /// graph refuses that recovery with `store.read_only`. Reports including
    /// plain `status` leave WAL recovery and missing side files to a writer.
    /// When the probe can't confirm local locking it refuses a WAL snapshot
    /// even if both side files exist.
    ///
    /// A read-only graph opened for a report ([`Kernel::open_for`] of a
    /// read with an authority leg: `show`, `list`, `search`, `goal
    /// current`) carries a store it can't read without writing (one no
    /// process holds, so SQLite would create its `-wal` and `-shm`; one
    /// that needs an upgrade or a crash recovery) as the call's local
    /// failure instead of refusing the open: the report runs and warns
    /// that it skipped the coordinator, and any other operation a call on
    /// it runs is refused with that failure. The store is
    /// skipped, never read immutable. Every other open refuses
    /// it, as before.
    fn check_store(&self) -> Result<Option<GraphError>, GraphError> {
        // The operation opens its store itself, after its request's checks,
        // under the same checks ([`GraphState::open_store`]).
        if self.store_opening == StoreOpening::Handler {
            return Ok(None);
        }
        let store = self.store()?;
        // These handlers read through scoped snapshots. Validate the store
        // the same way under a strict switch, even when its WAL is idle.
        if (self.options.read_only || mdkg_coord_sqlite::store_writes_forbidden())
            && matches!(
                self.options.report,
                Some(
                    "main.contains"
                        | "main.receipt"
                        | "queue.due"
                        | "msg.pending"
                        | "msg.digest"
                        | "msg.answered"
                        | "channel.list"
                        | "agents.events"
                        | "agents.events_follow"
                )
            )
        {
            return self.guarded(|| {
                Store::with_read_only_snapshot(store, |_| Ok(()))
                    .map(|_| None)
                    .map_err(|e| snapshot_error(e, &self.root))
            });
        }
        if self.store_opening == StoreOpening::Snapshot {
            // An idle WAL store, or a rollback-mode one, is checked without
            // a handle, since a handle on it would create its `-wal` and
            // `-shm`, at once or after a writer switched it to WAL.
            // No snapshot is kept, and a handler that reads
            // through `Store::with_read_only` (`Call::read_store_at`,
            // `Call::with_read_only_store`) creates neither.
            return self.guarded(|| match Store::open_read_only_unless_idle(store) {
                Ok(found) => {
                    let opened = match found {
                        ReadOnlyOpen::Open(store) => Some(*store),
                        ReadOnlyOpen::Absent => None,
                        ReadOnlyOpen::Idle => return Ok(None),
                    };
                    *self.snapshot.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((opened, std::time::Instant::now()));
                    Ok(None)
                }
                Err(error) if self.skips_unreadable && needs_a_write(&error) => {
                    Ok(Some(snapshot_error(error, &self.root)))
                }
                Err(error) => {
                    let damaged = is_damaged_store(&error);
                    match crate::store::OpenFailure::mapped(error, |e| {
                        snapshot_error(e, &self.root)
                    }) {
                        crate::store::OpenFailure::Unavailable(error) => Ok(Some(error)),
                        crate::store::OpenFailure::Refused(error)
                            if damaged && error.diagnostic.code == Code::CoordStoreFailed =>
                        {
                            Ok(None)
                        }
                        crate::store::OpenFailure::Refused(error) => Err(error),
                    }
                }
            });
        }
        match self.guarded(|| mdkg_coord_sqlite::check_on_open(store)) {
            Ok(found) if found.upgrade.is_none() => {
                if let Some(file) = found.checked {
                    *self.checked.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((file, std::time::Instant::now()));
                }
                Ok(None)
            }
            // A report never upgrades ([`OpenOptions::for_op`]): an older
            // store is refused unchanged, as a snapshot read refuses it,
            // before any check its call makes, an authorization among them.
            Ok(found) if self.options.report.is_some() && !self.options.read_only => {
                let (from, to) = found.upgrade.unwrap_or_default();
                let error = StoreError::ReadUpgradeRequired { from, to };
                // Observing status can recover a hot journal but still
                // reports an older schema as a snapshot refusal.
                if self.options.report == Some("coordination.status") {
                    Err(snapshot_error(error, &self.root))
                } else {
                    Err(store_error(error, &self.root))
                }
            }
            // A report on a read-only graph can't upgrade: the read-only
            // open's refusal is its calls' local failure.
            Ok(_) if self.skips_unreadable => match self.open_store_keeping_notices() {
                Err(e) => Ok(Some(e)),
                done => done,
            },
            Ok(_) => self.open_store_keeping_notices(),
            // Preserve hot rollback-journal recovery on a writable graph.
            // Reports must never open a writer to recover WAL or supply a
            // missing side file, even when the host permits upgrades.
            Err(StoreError::ReadRecoveryRequired(rusqlite::Error::SqliteFailure(code, _)))
                if !self.options.read_only
                    && code.extended_code == rusqlite::ffi::SQLITE_READONLY_ROLLBACK =>
            {
                self.open_store_keeping_notices()
            }
            Err(
                StoreError::ReadRecoveryRequired(_)
                | StoreError::ReadWouldCreate(_)
                | StoreError::ReadLockUnconfirmed
                | StoreError::ReadIdleWal,
            ) if !self.options.read_only && self.options.report.is_none() => {
                self.open_store_keeping_notices()
            }
            // A `-wal` or `-shm` beside a rollback-mode store refuses the
            // open, as the snapshot open above does: it isn't a damaged
            // store each operation meets, and no writer clears it, only
            // moving the side files aside.
            Err(e @ StoreError::StrayWalPair) => Err(self.guarded(|| store_error(e, &self.root))),
            // Refused untouched, with the hint that says how to recover it
            // (a writing command, without --read-only, at this root): the
            // hint reads the read-only switch, which holds inside `guarded`.
            // A report skips it.
            Err(e @ StoreError::ReadRecoveryRequired(_)) => {
                let e = self.guarded(|| crate::store::store_error_in(e, Some(&self.root)));
                if self.skips_unreadable {
                    Ok(Some(e))
                } else {
                    Err(e)
                }
            }
            Err(e) if self.skips_unreadable && needs_a_write(&e) => {
                Ok(Some(self.guarded(|| store_error(e, &self.root))))
            }
            // Mapped under the switch too: a read-only graph refuses a store
            // it can't use as the read's own.
            Err(e) => match crate::store::OpenFailure::mapped(e, |e| {
                self.guarded(|| store_error(e, &self.root))
            }) {
                crate::store::OpenFailure::Unavailable(error) => Ok(Some(error)),
                // A damaged store (one that doesn't open as a database)
                // doesn't refuse the open: each operation that opens the
                // store meets that failure, and a graph read warns that it
                // skipped the coordinator, as the CLI's reads do. A store
                // this build doesn't read, or one needing an upgrade or a
                // recovery, is refused above or by its own code.
                crate::store::OpenFailure::Refused(error)
                    if error.diagnostic.code == Code::CoordStoreFailed =>
                {
                    Ok(None)
                }
                crate::store::OpenFailure::Refused(error) => Err(error),
            },
        }
    }

    /// The ordinary local access failure a new call on the graph meets
    /// (`None` when the store is reachable, or there is no store), for
    /// the operations whose authority leg still runs ([`crate::Call::admit`]).
    /// A call checks the store again, as opening the graph does: a failure
    /// that has cleared is gone, a new one is found, and a store this
    /// build may not use (a newer one, one needing an upgrade or a
    /// recovery the options don't allow) refuses the call. Only the
    /// graph's first call, when its interface built it right after the
    /// open (`after_open`), takes what the open's check found instead, so
    /// a CLI, MCP or serve request checks its store once.
    pub(crate) fn store_failure(&self, after_open: bool) -> Result<Option<GraphError>, GraphError> {
        if self.store.is_none() {
            return Ok(None);
        }
        let opened = self
            .opened_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match opened {
            Some(failure) if after_open => Ok(failure),
            _ => self.check_store(),
        }
    }

    /// [`GraphState::open_store`] for the graph's own open check, keeping
    /// the store's upgrade notices for the first call's report.
    fn open_store_keeping_notices(&self) -> Result<Option<GraphError>, GraphError> {
        if let Some(store) = self.open_store()? {
            self.open_notices
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(crate::store::upgrade_notices(&store));
        }
        Ok(None)
    }

    /// The notices opening the graph left for a report, once: the first
    /// call to take them reports them, and the slot is empty after.
    pub(crate) fn take_open_notices(&self) -> Vec<Diagnostic> {
        std::mem::take(
            &mut *self
                .open_notices
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// The store, opened under the graph's switches. Every open re-checks
    /// the store's versions, so a store another process upgraded since is
    /// refused, not misread.
    pub(crate) fn open_store(&self) -> Result<Option<Store>, GraphError> {
        open_store(
            self.store()?,
            &self.root,
            self.options,
            self.lease_ttl_ms,
            &self.switch,
            self.checked(),
        )
    }

    /// [`GraphState::open_store`] for a read that writes only as upkeep
    /// (shown marks, due-body purges, a first open's creation or upgrade),
    /// and whether the store it gives is writable. A store that refuses write
    /// access is opened read-only instead, which creates, upgrades,
    /// recovers and purges nothing; any other failure (a lock, damage, a
    /// schema this build can't read) still fails, as
    /// [`crate::store::open_for_read`] does.
    pub(crate) fn open_store_or_read_only(&self) -> Result<(Option<Store>, bool), GraphError> {
        if self.options.read_only {
            return self.open_store().map(|store| (store, false));
        }
        let store = self.store()?;
        crate::store::unreachable_store(store)?;
        match Store::open_checked(
            store,
            self.lease_ttl_ms,
            self.options.upgrade,
            self.checked(),
        ) {
            Ok(opened) => Ok((Some(opened), true)),
            Err(e) if crate::store::write_access_denied(&e) => {
                let read = Store::open_read_only(store).map_err(|e| store_error(e, &self.root))?;
                read.map(|opened| (Some(opened), false))
                    .ok_or_else(|| store_error(e, &self.root))
            }
            Err(e) => Err(store_error(self.options.refusal(e), &self.root)),
        }
    }

    /// The read-only store a snapshot open's check opened, taken: by the
    /// first operation any call on the graph runs ([`Call::run`]), within
    /// [`CHECK_STANDS`] of the check. The outer `None` means there is none
    /// (too late, taken already, or a checked open); the inner one, that
    /// the check found no store. The slot is empty after, so no handle
    /// outlives the first operation.
    ///
    /// [`Call::run`]: crate::Call::run
    pub(crate) fn take_snapshot(&self) -> Option<Option<Store>> {
        let (store, at) = self
            .snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        (at.elapsed() < CHECK_STANDS).then_some(store)
    }

    /// The store file opening the graph found current, once: the first
    /// store open after the check takes it, within [`CHECK_STANDS`] of it,
    /// and skips its own first upgrade check while the store is still that
    /// file ([`Store::open_checked`]). Every later open checks again.
    fn checked(&self) -> Option<CheckedStore> {
        take_checked(&self.checked)
    }
}

/// Whether a read-only open's refusal is only that reading the store would
/// write: create its side files, upgrade it or recover it.
fn needs_a_write(e: &StoreError) -> bool {
    matches!(
        e,
        StoreError::ReadIdleWal
            | StoreError::ReadWouldCreate(_)
            | StoreError::ReadUpgradeRequired { .. }
            | StoreError::ReadRecoveryRequired(_)
            | StoreError::WritesForbidden
    )
}

fn is_damaged_store(e: &StoreError) -> bool {
    matches!(e, StoreError::BadMeta(_))
        || matches!(e, StoreError::Sqlite(e) if !matches!(e, rusqlite::Error::SqliteFailure(c, _) if c.extended_code == rusqlite::ffi::SQLITE_BUSY_RECOVERY))
}

/// [`GraphState::checked`]'s slot, taken: the file, if it was found
/// within [`CHECK_STANDS`]; the slot is empty after.
fn take_checked(slot: &Mutex<Option<(CheckedStore, std::time::Instant)>>) -> Option<CheckedStore> {
    slot.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .filter(|(_, at)| at.elapsed() < CHECK_STANDS)
        .map(|(file, _)| file)
}

/// The store at `store`, opened under `options` and `switch`: for queries
/// only when read-only (`None` when there's no store yet), else upgraded
/// only when `options` allow it. A refusal's hints name `root`, the folder
/// to run a writer in ([`store_error`]). `checked` is the file a graph's
/// open check just found current ([`Store::open_checked`]).
pub(crate) fn open_store(
    store: &Path,
    root: &Path,
    options: OpenOptions,
    lease_ttl_ms: u64,
    switch: &Switch,
    checked: Option<CheckedStore>,
) -> Result<Option<Store>, GraphError> {
    if options.read_only {
        return switch.guarded(|| Store::open_read_only(store).map_err(|e| store_error(e, root)));
    }
    Store::open_checked(store, lease_ttl_ms, options.upgrade, checked)
        .map(Some)
        .map_err(|e| store_error(options.refusal(e), root))
}

fn store_present(path: &Path) -> Result<bool, GraphError> {
    match path.try_exists() {
        Ok(false) => {
            crate::store::unreachable_store(path)?;
            Ok(false)
        }
        Ok(true) => Ok(true),
        Err(e) => Err(GraphError::failure(
            Code::CoordStoreFailed,
            format!("can't read the coordinator store {}: {e}", path.display()),
        )
        .with_hint("check the permissions of the git folder's mdkg/ folder")),
    }
}

impl GraphState {
    /// The store for a read, opened read-only without creating, upgrading,
    /// or recovering it (`None` while there is no store yet).
    pub(crate) fn open_store_for_read(
        &self,
        snapshot: Option<Option<Store>>,
    ) -> Result<Option<Store>, GraphError> {
        let path = self.store()?;
        if !store_present(path)? {
            return Ok(None);
        }
        if self.options.read_only {
            return snapshot.map_or_else(|| self.open_store(), Ok);
        }
        let opened = match snapshot {
            Some(store) => store,
            None => self.guarded(|| {
                Store::open_read_only(path).map_err(|e| snapshot_error(e, &self.root))
            })?,
        };
        if opened.is_none() && store_present(path)? {
            // A store file with no schema (0-byte or 0-table, even with a
            // nonempty WAL) is never treated as absent or made again by a read:
            // its records may be lost.
            return Err(crate::store::uninitialized_error(path));
        }
        Ok(opened)
    }

    /// Runs `read` on a read-only store without creating, upgrading, or adding
    /// WAL/SHM side files to a cold current-schema store (`Ok(None)` when absent).
    ///
    /// Under explicit read-only policy (`self.options.read_only`) when not
    /// skipping unreadable stores for a report (`self.skips_unreadable`), uses
    /// [`Store::with_read_only_snapshot`] so cold WAL stores are read through
    /// the sidecar-free locked immutable snapshot path instead of failing with
    /// `store.read_idle_wal`.
    pub(crate) fn with_store_for_read<T>(
        &self,
        snapshot: Option<Option<Store>>,
        mut read: impl FnMut(&mut Store) -> Result<T, GraphError>,
    ) -> Result<Option<T>, GraphError> {
        let path = self.store()?;
        if !store_present(path)? {
            return Ok(None);
        }
        if snapshot.is_some() || self.skips_unreadable {
            let Some(mut store) = self.open_store_for_read(snapshot)? else {
                return Ok(None);
            };
            return read(&mut store).map(Some);
        }
        // The read's own outcome is the probe's value, so a retry drops a
        // discarded attempt's error with the attempt.
        let out = self.guarded(|| {
            Store::with_read_only_snapshot(path, |store| Ok(read(store)))
                .map_err(|e| snapshot_error(e, &self.root))
        })?;
        match out.transpose()? {
            Some(value) => Ok(Some(value)),
            None => {
                if store_present(path)? {
                    return Err(crate::store::uninitialized_error(path));
                }
                Ok(None)
            }
        }
    }

    /// Store handle for `entry fix` preflight: read-only when current, absent
    /// without creating `coord.sqlite`, policy-refused without mutating when
    /// upgrades are disallowed, and scratch-copied for allowed upgrades or hot
    /// journals so refused fixes leave the live store byte-for-byte unchanged.
    pub(crate) fn open_fix_preflight_store(
        &self,
    ) -> Result<Option<mdkg_coord_sqlite::entries::FixPreflight>, GraphError> {
        let path = self.store()?;
        if self.options.read_only {
            return self
                .open_store()
                .map(|o| o.map(mdkg_coord_sqlite::entries::FixPreflight::direct));
        }
        if !store_present(path)? {
            return Ok(None);
        }
        let opened = Store::open_fix_preflight(path, self.lease_ttl_ms, self.options.upgrade)
            .map_err(|e| store_error(self.options.refusal(e), &self.root))?;
        if opened.is_none() && store_present(path)? {
            return Err(crate::store::uninitialized_error(path));
        }
        Ok(opened)
    }
}

/// Maps a snapshot read-only open error: preserves [`store_error`]'s
/// future-schema diagnostic while keeping `ReadUpgradeRequired` on
/// `store_error_in`.
pub(crate) fn snapshot_error(e: StoreError, root: &Path) -> GraphError {
    if matches!(e, StoreError::Schema(_)) {
        store_error(e, root)
    } else {
        crate::store::store_error_in(e, Some(root))
    }
}

/// The graph error for a store that can't be opened, by the one mapping
/// every interface reports ([`crate::store::store_error_in`], its hints
/// naming the graph `root`), except that a writable open names a newer
/// store and one that needs an upgrade by their own codes. A read-only open
/// uses the read's own diagnostic, including
/// for a newer store.
pub(crate) fn store_error(e: StoreError, root: &Path) -> GraphError {
    let read_only = mdkg_coord_sqlite::store_writes_forbidden();
    if read_only && matches!(e, StoreError::Schema(_)) {
        // A read can't use a store a newer build moved on: refused as
        // the read's own, as an upgrade or a recovery it can't make is.
        return GraphError::usage(Code::StoreReadOnly, e.to_string()).with_hint(format!(
            "a newer mdkg upgraded this store; read it with that build, with --root {}",
            root.display()
        ));
    }
    let code = match &e {
        _ if read_only => None,
        StoreError::Schema(_) => Some(Code::CoordStoreTooNew),
        StoreError::UpgradeRefused { .. } | StoreError::ReadUpgradeRequired { .. } => {
            Some(Code::CoordStoreUpgradeNeeded)
        }
        _ => None,
    };
    let mut error = crate::store::store_error_in(e, Some(root));
    if let Some(code) = code {
        error.diagnostic.code = code;
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_gets_its_own_kernels_wake_safety_poll() {
        let interval = std::time::Duration::from_millis(25);
        let configured = Kernel::new(Options {
            wake_safety_poll: Some(interval),
            ..Options::default()
        });
        let default = Kernel::new(Options::default());
        let call = |kernel: &Kernel| {
            kernel
                .at(Path::new("."), OpenOptions::default())
                .unwrap()
                .call(crate::Caller::this_process())
                .unwrap()
        };
        assert_eq!(call(&configured).wake_safety_poll(), Some(interval));
        assert_eq!(call(&default).wake_safety_poll(), None);
    }

    /// The open check stands in for one store open only, and only soon
    /// after it: the first open takes it, a later one checks again, and a
    /// check older than [`CHECK_STANDS`] is dropped.
    #[test]
    fn the_open_check_stands_in_for_the_first_open_soon_after_only() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-api-checked-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(Store::open_with(&path, 1_000, Upgrade::Allow).unwrap());
        let file = mdkg_coord_sqlite::check_on_open(&path)
            .unwrap()
            .checked
            .expect("a current store is checked");

        let slot = Mutex::new(Some((file, std::time::Instant::now())));
        assert_eq!(take_checked(&slot), Some(file), "the first open");
        assert_eq!(take_checked(&slot), None, "a later open");

        let long_ago = std::time::Instant::now()
            .checked_sub(CHECK_STANDS * 2)
            .expect("an instant before the check");
        let slot = Mutex::new(Some((file, long_ago)));
        assert_eq!(take_checked(&slot), None, "a stale check");
        assert!(slot.lock().unwrap().is_none(), "dropped");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn request_is_non_writing_handles_bool_and_text_flags() {
        use serde_json::json;
        assert!(request_is_non_writing("node.batch", &json!({"dry": true})));
        assert!(request_is_non_writing(
            "node.batch",
            &json!({"dry": "true"})
        ));
        assert!(request_is_non_writing("node.batch", &json!({"dry": "1"})));
        // `batch::switch` treats empty/whitespace text as true (HTTP query `?dry=`).
        assert!(request_is_non_writing("node.batch", &json!({"dry": ""})));
        assert!(request_is_non_writing("node.batch", &json!({"dry": "   "})));
        assert!(!request_is_non_writing(
            "node.batch",
            &json!({"dry": false})
        ));
        assert!(!request_is_non_writing(
            "node.batch",
            &json!({"dry": "false"})
        ));
        assert!(!request_is_non_writing("node.batch", &json!({"dry": "0"})));
        assert!(!request_is_non_writing("node.batch", &json!({})));

        assert!(request_is_non_writing("node.format", &json!({})));
        assert!(request_is_non_writing(
            "node.format",
            &json!({"write": false})
        ));
        assert!(!request_is_non_writing(
            "node.format",
            &json!({"write": true})
        ));

        assert!(request_is_non_writing(
            "msg.wait",
            &json!({"no_mark": true})
        ));
        assert!(request_is_non_writing(
            "msg.wait",
            &json!({"no_mark": "true"})
        ));
        // Named watch requires acquiring/updating a watch lease even with no_mark.
        assert!(!request_is_non_writing(
            "msg.wait",
            &json!({"no_mark": true, "watch": "w1"})
        ));
        assert!(!request_is_non_writing(
            "msg.wait",
            &json!({"no_mark": "true", "watch": "w1"})
        ));

        assert!(request_is_non_writing(
            "msg.inbox",
            &json!({"no_mark": "true"})
        ));
        assert!(!request_is_non_writing(
            "msg.inbox",
            &json!({"no_mark": "true", "mark_shown": ["1/abc/m1"]})
        ));

        // Invalid conditional flag values fail handler decoding before any write,
        // so binding must stay non-writing and never replay pending intents.
        assert!(request_is_non_writing(
            "node.batch",
            &json!({"dry": "TRUE"})
        ));
        assert!(request_is_non_writing(
            "config.set",
            &json!({"dry_run": "TRUE"})
        ));
        assert!(request_is_non_writing(
            "skills.sync",
            &json!({"dry_run": "TRUE"})
        ));
        assert!(request_is_non_writing(
            "context.render",
            &json!({"check": "TRUE"})
        ));
        assert!(request_is_non_writing(
            "graph.remote_approve",
            &json!({"dry_run": true})
        ));
        assert!(request_is_non_writing(
            "graph.migrate_ref",
            &json!({"dry_run": "1"})
        ));
        for flag in [json!(true), json!(" true "), json!("invalid")] {
            assert!(request_is_non_writing(
                "main.wave",
                &json!({"dry_run": flag})
            ));
        }
        for flag in [json!(false), json!(" false "), json!(null)] {
            assert!(!request_is_non_writing(
                "main.wave",
                &json!({"dry_run": flag})
            ));
        }
        assert!(!request_is_non_writing("main.wave", &json!({})));

        assert!(request_is_non_writing("config.show", &json!({})));
        assert!(request_is_non_writing("config.metadata", &json!({})));
        assert!(!request_is_non_writing("config.get", &json!({})));
        assert!(!request_is_non_writing("config.validate", &json!({})));

        // Every op name referenced by `request_is_non_writing` must be a real
        // registered operation in `mdkg_api`.
        for op in [
            "graph.validate",
            "graph.conflicts",
            "skills.list",
            "skills.show",
            "skills.validate",
            "config.show",
            "config.metadata",
            "context.show",
            "msg.pending",
            "msg.answered",
            "msg.digest",
            "msg.decisions",
            "msg.health",
            "msg.stats",
            "msg.list",
            "lease.stats",
            "entry.gate_many",
            "entry.landing_order",
            "node.batch",
            "node.format",
            "work.localize",
            "graph.remote_approve",
            "config.set",
            "config.unset",
            "graph.migrate_ref",
            "main.wave",
            "skills.sync",
            "context.render",
            "msg.inbox",
            "msg.thread",
            "msg.wait",
        ] {
            assert!(
                crate::find(op).is_some(),
                "request_is_non_writing references unregistered op {op}"
            );
        }
    }
}
