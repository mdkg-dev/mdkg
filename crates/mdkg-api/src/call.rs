//! One operation's context: a [`Call`], built only by [`Graph::call`] or
//! [`Folder::call`], and the one path every interface runs an operation
//! through ([`Call::run`]).

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{
    Caller, Clock, Ctx, GraphRef, Kind, OpSpec, Parts, Report, Request, Scope, Transport,
    sub::Opened,
};

use crate::kernel::{Folder, FolderState, Graph, GraphState, Host, Switch};
use crate::op::{Held, Typed};

/// The machine a call in this process runs as. A linked host enrols no
/// machine of its own; its calls are the host's, as the CLI's are.
const LOCAL_MACHINE: &str = "local";

/// Inputs captured by an interface, separate from the operation's request
/// and caller identity. The defaults read no process environment.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct CallInputs {
    pub peer_status: Option<crate::reach::peer::PeerStatus>,
    pub peer_mailbox: Option<String>,
    pub watch_owner: Option<String>,
    pub trust: mdkg_git::WorktreeTrust,
    pub main_ref: Option<String>,
    /// An additional full Git ref on which this room lands reviewed code.
    /// The host supplies it from the room's configuration. A ranged review
    /// send resolves it in the call's repository when the round opens.
    pub review_landing_ref: Option<String>,
    pub env: crate::config::CallerEnv,
    pub clock: Option<Clock>,
    /// Whether an interface named the actor rather than using its folder default.
    pub actor_named: Option<bool>,
    /// Whether the interface explicitly overrode the caller's actor.
    pub actor_override: Option<bool>,
    /// Git config paths captured by the interface for the repository trust cache.
    pub git_config_files: Option<Vec<PathBuf>>,
    /// Host configuration for a commit that must be created without Git children.
    pub git_commit_config: mdkg_git::plumbing::ident::CommitConfig,
    /// Whether the caller's environment sets a variable that changes how
    /// git finds a repository (`GIT_CEILING_DIRECTORIES` and the like), so
    /// discovery is left to git. The default reads no process environment.
    pub git_discovery_overridden: bool,
    /// Existing target restrictions supplied by the calling interface.
    pub leases: crate::leases::inputs::Admission,
    /// Debug-build write fault hooks, captured explicitly by the CLI.
    /// Defaults inject no fault, including in a server process.
    pub crash_after: Option<String>,
    pub fail_after: Option<String>,
    /// The host's discovery of legacy projections in a migration source.
    /// An interface with no launcher leaves this empty.
    pub migration_projections: Option<crate::migrate::ProjectionDiscovery>,
    /// Debug-build migration faults captured by the CLI, empty for other callers.
    pub migration_faults: crate::migrate::Faults,
    /// Why the interface reads no graph config for this call: the CLI's
    /// status run in a graph checkout that needs repair, whose config
    /// can't be trusted. `None` (the default) reads it.
    pub config_unread: Option<String>,
    /// Optional cancellation for a read call.
    /// Call [`crate::sub::cancel`] to set the flag and wake the waiter.
    /// The cancelled call answers `api.draining`. Serve cancels when the
    /// client goes away or serve stops, and MCP cancels at the client's
    /// request. With `None` (the default), the call has no external cancel.
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Optional deadline for a call that waits before returning readiness
    /// (such as the idle-WAL watch open loop). When the deadline passes
    /// before readiness, the open returns `api.draining`. `None` (the default)
    /// waits until ready or cancelled.
    pub deadline: Option<std::time::Instant>,
    /// Whether the interface builds this call right after opening its
    /// graph, with nothing between: the call then takes what the open's
    /// store check found instead of checking the store again, as each
    /// CLI, MCP and serve request does with the graph it opens for it.
    /// Only a graph's first call can take it. `false` (the default)
    /// checks the store again ([`Graph::call`]).
    pub after_open: bool,
    /// Why the interface has no default actor for the call (the CLI: its
    /// worktree's repository didn't open, so there's no folder name to
    /// act as), added to the hint of the refusal of an operation that
    /// needs an actor when none is named. `None` (the default) adds
    /// nothing.
    pub no_actor_hint: Option<String>,
    /// Whether the interface couldn't identify the caller's process (serve's
    /// loopback listener, which has no peer pid), a transport fact it
    /// captures at ingress. No turn check can judge such a caller, so a
    /// person's operations the kernel otherwise refuses only inside a turn
    /// are refused outright (`api.actor_not_allowed`): their ledger writes
    /// (an `entry` write, `done` with a residual) and their mail (`msg
    /// send`) ([`Call::run`]). `false` (the default): the caller's process
    /// is the interface's own, or one it identified.
    pub caller_unidentified: bool,
}

impl CallInputs {
    /// Existing write-contract fault hook. Release builds ignore it.
    pub fn fault(&self, step: &str) -> Result<(), GraphError> {
        if !cfg!(debug_assertions) {
            return Ok(());
        }
        if self.crash_after.as_deref() == Some(step) {
            std::process::exit(86);
        }
        if self.fail_after.as_deref() == Some(step) {
            return Err(GraphError::failure(
                Code::IoWriteFailed,
                format!("a write failed after `{step}` (injected)"),
            ));
        }
        Ok(())
    }

    /// Run one synchronous part of a request with its explicit inputs.
    /// Nested calls and unwinds restore the parent, and nothing changes
    /// the process environment or another thread's context.
    pub fn scope<T>(&self, f: impl FnOnce() -> T) -> T {
        mdkg_git::with_worktree_trust(&self.trust, || {
            mdkg_git::with_main_ref(self.main_ref.as_deref(), || {
                mdkg_git::with_discovery_overridden(self.git_discovery_overridden, || {
                    mdkg_git::discover::with_include_home(self.env.home.as_deref(), f)
                })
            })
        })
    }
}

impl Graph {
    /// A call on this graph for `caller`, acting as the caller's own actor
    /// (its `MDKG_ACTOR`). The kernel never makes one up (an interface
    /// resolves its own default, as the CLI does with the worktree's
    /// folder name): a call that names none, or only a blank one, acts as
    /// no one, and runs only an operation the registry marks as needing
    /// no actor ([`OpSpec::needs_actor`]); any other is refused when it
    /// runs.
    ///
    /// A caller other than this process is judged under the trusted-callers
    /// rule: this program, or the program that ran this process (the
    /// `--as-caller-pid` rule), must be one `coordination.trusted_callers` in
    /// the user config names, or the call is `run.caller_untrusted`; a caller
    /// that has exited is `run.caller_unreadable`. [`Caller::this_process`]
    /// needs no listing.
    ///
    /// Each call checks the graph's store as opening the graph does
    /// ([`Kernel::open`](crate::Kernel::open)), so a handle kept across
    /// calls neither keeps a local access failure that has cleared nor
    /// misses one that's new: only an interface's call built right after
    /// the open takes what the open found ([`CallInputs::after_open`]),
    /// whatever time has passed since. A store this
    /// build may not use (a newer one, or one needing an upgrade or a
    /// recovery the graph's options don't allow) refuses the call, as it
    /// refuses the open.
    pub fn call(&self, caller: Caller) -> Result<Call, GraphError> {
        self.call_as(caller, None)
    }

    /// [`Graph::call`], acting as `actor` when it names one: the CLI's
    /// `--as`.
    pub fn call_as(&self, caller: Caller, actor: Option<String>) -> Result<Call, GraphError> {
        self.call_via(caller, actor, Transport::Library, None)
    }

    /// [`Graph::call_as`] for a call that came through `transport` (the
    /// CLI, MCP or serve, each dispatching to the kernel), carrying the
    /// idempotency key its request named, if any.
    pub fn call_via(
        &self,
        caller: Caller,
        actor: Option<String>,
        transport: Transport,
        idempotency_key: Option<String>,
    ) -> Result<Call, GraphError> {
        self.call_via_with(
            caller,
            actor,
            transport,
            idempotency_key,
            CallInputs::default(),
        )
    }

    /// A call with inputs captured by its interface, separate from request data.
    pub fn call_via_with(
        &self,
        caller: Caller,
        actor: Option<String>,
        transport: Transport,
        idempotency_key: Option<String>,
        mut inputs: CallInputs,
    ) -> Result<Call, GraphError> {
        let (ctx, actor) = self.host.ctx(
            caller,
            actor,
            transport,
            idempotency_key,
            self.state.lease_ttl_ms,
            &mut inputs,
        )?;
        let after_open = inputs.after_open;
        let local_store_failure = inputs.scope(|| self.state.store_failure(after_open))?;
        Ok(Call {
            ctx,
            actor,
            tip: crate::kernel::bound_tip(&self.state),
            scope: CallScope::Graph(Arc::clone(&self.state)),
            host: Arc::clone(&self.host),
            inputs,
            traceparent: None,
            local_store_failure,
            snapshot: Mutex::new(None),
            store_notices: Mutex::new(Vec::new()),
            ref_lock: Mutex::new(None),
        })
    }
}

impl Folder {
    /// A call in this folder for `caller`, under [`Graph::call`]'s rules:
    /// the same trusted-callers check, and an actor it names or the
    /// caller's own, never one made up.
    pub fn call(&self, caller: Caller) -> Result<Call, GraphError> {
        self.call_as(caller, None)
    }

    /// [`Folder::call`], acting as `actor` when it names one.
    pub fn call_as(&self, caller: Caller, actor: Option<String>) -> Result<Call, GraphError> {
        self.call_via(caller, actor, Transport::Library, None)
    }

    /// [`Folder::call_as`] for a call that came through `transport`, as
    /// [`Graph::call_via`].
    pub fn call_via(
        &self,
        caller: Caller,
        actor: Option<String>,
        transport: Transport,
        idempotency_key: Option<String>,
    ) -> Result<Call, GraphError> {
        self.call_via_with(
            caller,
            actor,
            transport,
            idempotency_key,
            CallInputs::default(),
        )
    }

    /// A call with inputs captured by its interface, separate from request data.
    pub fn call_via_with(
        &self,
        caller: Caller,
        actor: Option<String>,
        transport: Transport,
        idempotency_key: Option<String>,
        mut inputs: CallInputs,
    ) -> Result<Call, GraphError> {
        let (ctx, actor) = self.host.ctx(
            caller,
            actor,
            transport,
            idempotency_key,
            self.state.lease_ttl_ms,
            &mut inputs,
        )?;
        Ok(Call {
            ctx,
            actor,
            tip: None,
            scope: CallScope::Folder(Arc::clone(&self.state)),
            host: Arc::clone(&self.host),
            inputs,
            traceparent: None,
            local_store_failure: None,
            snapshot: Mutex::new(None),
            store_notices: Mutex::new(Vec::new()),
            ref_lock: Mutex::new(None),
        })
    }
}

impl Host {
    /// A call's context for `caller`, acting as `actor` or the caller's
    /// own, after the trusted-callers check: one rule for a graph's calls
    /// and a folder's.
    fn ctx(
        &self,
        caller: Caller,
        actor: Option<String>,
        transport: Transport,
        idempotency_key: Option<String>,
        lease_ttl_ms: u64,
        inputs: &mut CallInputs,
    ) -> Result<(Ctx, Option<String>), GraphError> {
        inputs.scope(|| self.vouch(&caller))?;
        let actor_override = actor.is_some();
        let actor = actor
            .or_else(|| caller.actor.clone())
            .filter(|a| !a.trim().is_empty());
        inputs.actor_named.get_or_insert(actor.is_some());
        inputs.actor_override.get_or_insert(actor_override);
        let turn = caller
            .mark
            .as_ref()
            .and_then(|m| m.to_str())
            .map(str::to_owned);
        Ctx::local(
            LOCAL_MACHINE.to_string(),
            None,
            Parts {
                // A context always names someone; a call that names no one
                // runs only what needs no one (`admit`).
                actor: actor.clone().unwrap_or_default(),
                agent: None,
                turn,
                transport,
                idempotency_key,
                clock: inputs.clock.unwrap_or(Clock {
                    now_ms: (self.clock)(),
                    lease_ttl_ms,
                }),
                trust: inputs.trust.clone(),
            },
        )
        .map_err(|d| GraphError::new(ErrorKind::Usage, *d))
        .map(|ctx| (ctx.with_caller(caller), actor))
    }

    /// The R3 check: another process's call only from a trusted program, or
    /// from one a trusted program ran.
    fn vouch(&self, caller: &Caller) -> Result<(), GraphError> {
        if caller.pid == std::process::id() {
            return Ok(());
        }
        let refused = |why: String| {
            GraphError::usage(
                Code::ConfigInvalid,
                format!("a call for another process was refused: {why}"),
            )
        };
        let user = self.user_config.clone().map_err(refused)?;
        let trusted = mdkg_session::caller::trusted_callers(user.as_deref()).map_err(refused)?;
        // A program that can't find itself is listed nowhere.
        let exe = self.exe.as_deref().unwrap_or(Path::new(""));
        mdkg_session::caller::vouch_call(caller.pid, exe, &trusted)
            .map_err(mdkg_session::error::RunError::into_graph_error)
    }
}

/// Where a call runs: on an opened graph, or in a folder with none.
#[derive(Debug)]
pub(crate) enum CallScope {
    Graph(Arc<GraphState>),
    Folder(Arc<FolderState>),
}

/// One operation's context on one graph, or in one folder: who acts, for
/// which caller, with its own notices. Opaque: only [`Graph::call`] and
/// [`Folder::call`] build one, and nothing changes its actor, turn or caller
/// after.
pub struct Call {
    ctx: Ctx,
    /// The actor named, if any: a call that names none runs only an
    /// operation that needs none.
    actor: Option<String>,
    scope: CallScope,
    host: Arc<Host>,
    pub(crate) inputs: CallInputs,
    /// The W3C trace the call's records carry ([`Call::with_traceparent`]).
    traceparent: Option<String>,
    /// The ordinary local store failure the call met when it was built
    /// ([`Call::local_store_failure`]).
    local_store_failure: Option<GraphError>,
    /// The graph's snapshot store, while the operation it was opened for
    /// runs ([`Call::take_snapshot`]).
    snapshot: Mutex<Option<Option<Store>>>,
    /// Upgrade notices from a store opened inside this call's handler.
    store_notices: Mutex<Vec<Diagnostic>>,
    /// The graph-ref binding the call made for itself
    /// ([`Call::bind_ref_context`]), held until the call ends.
    ref_lock: Mutex<Option<crate::kernel::FilesLock>>,
    /// The graph ref's tip the call reads the graph at, when its
    /// interface bound the tip itself ([`Graph::bind_tip_files`]).
    tip: Option<Arc<crate::graph_ref::TipFiles>>,
}

impl Call {
    pub(crate) fn fault(&self, step: &str) -> Result<(), GraphError> {
        self.inputs.fault(step)
    }
    /// The interface's explicit environment inputs.
    pub fn env(&self) -> &crate::config::CallerEnv {
        &self.inputs.env
    }

    /// Whether the interface cancelled this call.
    pub fn cancelled(&self) -> bool {
        self.inputs
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// The W3C `traceparent` the records this call appends carry, in
    /// place of any this process has: its interface's choice, since one
    /// process may serve many callers. The CLI's is its `--traceparent`
    /// (else `$TRACEPARENT`), and an MCP server passes its session's on to
    /// each tool call; `serve` passes none, since its own trace is no
    /// caller's. By default a call carries none.
    pub fn with_traceparent(mut self, traceparent: Option<String>) -> Self {
        self.traceparent = traceparent;
        self
    }

    /// The operation's clock and store TTL, captured once for this call.
    pub fn clock(&self) -> Clock {
        self.ctx.clock
    }

    /// The host's interval for doorbell safety looks.
    pub fn wake_safety_poll(&self) -> Option<std::time::Duration> {
        self.host().wake_safety_poll
    }

    /// The folder a call runs in: a folder call's own, or a graph call's
    /// root.
    pub fn folder(&self) -> &Path {
        match &self.scope {
            CallScope::Graph(graph) => &graph.root,
            CallScope::Folder(folder) => &folder.folder,
        }
    }

    /// The graph a call runs on; a folder call's refusal, `api.unsupported`.
    /// Binds a graph-ref graph's cache for this call alone, when nothing
    /// bound the graph's files and the cache is already at the graph ref's
    /// tip, holding its shared lock until the call ends: a session's lease
    /// move ([`crate::leases::session`]), on an operation that reads the
    /// graph's files only when it has leases to move, so its interface binds
    /// nothing. It starts no git process, refreshes nothing and never waits:
    /// with the cache behind the tip, or a write holding the graph, it binds
    /// nothing, and the lease move is [`crate::leases::inputs::Inputs::of`]'s
    /// refusal as before. Nothing on a checkout's graph, or one already
    /// bound.
    pub(crate) fn bind_ref_context(&self) -> Result<(), GraphError> {
        let graph = self.graph()?;
        let bound = graph
            .ref_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if graph.mode != crate::Mode::Ref || bound {
            return Ok(());
        }
        if let Some(lock) = self.inputs.scope(|| graph.bind_current_files())? {
            *self.ref_lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(lock);
        }
        Ok(())
    }

    pub(crate) fn graph(&self) -> Result<&Arc<GraphState>, GraphError> {
        match &self.scope {
            CallScope::Graph(graph) => Ok(graph),
            CallScope::Folder(folder) => Err(GraphError::usage(
                Code::ApiUnsupported,
                format!(
                    "{} is a folder, with no graph opened: this operation runs on a graph",
                    folder.folder.display()
                ),
            )),
        }
    }

    /// The write switch of the call's graph or folder.
    pub(crate) fn switch(&self) -> &Arc<Switch> {
        match &self.scope {
            CallScope::Graph(graph) => &graph.switch,
            CallScope::Folder(folder) => &folder.switch,
        }
    }

    /// The coordinator store of the repository that holds the call's
    /// folder, found as `doctor --only store` finds it: from the `.git`
    /// entry there or above, with no git process, refusing the caller's
    /// GIT_DIR or GIT_COMMON_DIR, which git would follow but this reading
    /// doesn't. Nothing is opened, so a store that won't open is still
    /// found.
    pub(crate) fn folder_store_path(&self) -> Result<PathBuf, GraphError> {
        let folder = self.folder();
        let failed = |why: String| {
            GraphError::new(
                ErrorKind::Failure,
                Diagnostic::error(Code::IoGitFailed, why),
            )
        };
        match crate::doctor::store_location(folder, &self.env().git_overrides()) {
            Ok(Some(store)) => Ok(store),
            Ok(None) => Err(
                failed(format!("{} isn't in a git repository", folder.display()))
                    .with_hint("the coordinator store is the git repository's: run this in one"),
            ),
            Err(why) => Err(failed(format!("can't find the store: {why}"))),
        }
    }

    /// The store at `store`, opened under the call's switches.
    pub(crate) fn open_store_at(&self, store: &Path) -> Result<Option<Store>, GraphError> {
        let (options, lease_ttl_ms) = match &self.scope {
            CallScope::Graph(graph) => (graph.options, graph.lease_ttl_ms),
            CallScope::Folder(folder) => (folder.options, folder.lease_ttl_ms),
        };
        crate::kernel::open_store(
            store,
            self.folder(),
            options,
            lease_ttl_ms,
            self.switch(),
            None,
        )
    }

    /// `path` as the caller named it: an absolute path as it is, and a
    /// relative one in the caller's own folder ([`Caller::cwd`]), never in
    /// this process's. A relative path from a caller whose folder isn't
    /// known names nothing, and is refused.
    pub(crate) fn caller_path(&self, path: &str) -> Result<PathBuf, GraphError> {
        self.caller_path_buf(Path::new(path))
    }

    /// [`Self::caller_path`] preserving raw OS path bytes (never lossy UTF-8).
    pub(crate) fn caller_path_buf(&self, path: &Path) -> Result<PathBuf, GraphError> {
        if path.is_absolute() {
            return Ok(path.to_path_buf());
        }
        let folder = self
            .caller()
            .and_then(|c| c.cwd.as_deref())
            .ok_or_else(|| {
                GraphError::usage(
                    Code::UsageInvalidArguments,
                    format!(
                        "{} is relative, and the caller's folder isn't known",
                        path.display()
                    ),
                )
                .with_hint("name it by an absolute path")
            })?;
        Ok(folder.join(path))
    }

    /// The actor the call acts as; `None` for a call that names none,
    /// which runs only an operation that needs no actor.
    pub fn actor(&self) -> Option<&str> {
        self.actor.as_deref()
    }

    /// Whether the interface named this actor, for the same validation hints
    /// as a CLI default taken from the worktree's folder.
    pub fn actor_named(&self) -> bool {
        self.inputs.actor_named.unwrap_or(self.actor.is_some())
    }

    /// Whether the interface overrode the caller's actor explicitly.
    pub fn actor_override(&self) -> bool {
        self.inputs.actor_override.unwrap_or(false)
    }

    /// The top folder of the checkout the call's graph is in, where its
    /// turn and worktree checks look ([`Graph::top`]): the root, except
    /// for a graph in a folder inside a checkout. A folder call's is its
    /// folder.
    pub fn top(&self) -> &Path {
        match &self.scope {
            CallScope::Graph(graph) => &graph.top,
            CallScope::Folder(folder) => &folder.folder,
        }
    }

    /// The time now, in milliseconds since the Unix epoch, from the
    /// kernel's clock ([`crate::Options::clock`]).
    pub fn now_ms(&self) -> u64 {
        (self.host.clock)()
    }

    /// The folder a graph read reads the graph's files from: a checkout's
    /// root, or in graph-ref mode the graph ref's files its interface
    /// bound ([`Graph::bind_files`]). A graph-ref graph whose files
    /// nothing bound is `config.missing`: its checkout holds no graph.
    ///
    /// A call bound to the graph ref's tip itself ([`Graph::bind_tip_files`])
    /// has no such folder: only the operations that read at a tip
    /// ([`crate::kernel::reads_at_tip`]) run there, through
    /// [`Call::graph_config`] and [`Call::graph_index`], and any other
    /// refuses with `api.unsupported`.
    pub fn files(&self) -> Result<&Path, GraphError> {
        if let Some(tip) = &self.tip {
            return Err(GraphError::usage(
                Code::ApiUnsupported,
                format!(
                    "this call reads the graph ref's tip {} from git, with no graph files \
                     folder: only {} read there",
                    tip.commit(),
                    crate::kernel::TIP_READS.join(" and ")
                ),
            )
            .with_hint(format!(
                "bind the graph files with Graph::bind_call_files, or run `{BIN} status` \
                 to refresh the cache before using Graph::bind_current_files"
            )));
        }
        self.graph()?.files()
    }

    /// The graph ref's tip the call reads at, when its interface bound the
    /// tip itself ([`Graph::bind_tip_files`]).
    pub(crate) fn tip(&self) -> Option<&Arc<crate::graph_ref::TipFiles>> {
        self.tip.as_ref()
    }

    /// The graph's config, as the call reads the graph: from its files
    /// ([`Call::files`]), or at the graph ref's tip.
    pub(crate) fn graph_config(&self) -> Result<mdkg_graph::Config, GraphError> {
        match &self.tip {
            Some(tip) => Ok(tip.config().clone()),
            None => mdkg_graph::config::load(self.files()?),
        }
    }

    /// The graph's index under `config` ([`Call::graph_config`]'s), as the
    /// call reads the graph.
    pub(crate) fn graph_index(
        &self,
        config: &mdkg_graph::Config,
    ) -> Result<mdkg_graph::Index, GraphError> {
        match &self.tip {
            Some(tip) => Ok(tip.index().clone()),
            None => mdkg_graph::index::build(self.files()?, config),
        }
    }

    /// An ordinary failure opening this graph's local coordinator store,
    /// as the call found it when it was built: the graph's open check for
    /// an interface's first call made right after the open
    /// ([`CallInputs::after_open`]), else the call's own check
    /// ([`Graph::call`]). An operation with an authority leg reports it
    /// beside that leg's result; other operations refuse before their
    /// handler runs. A folder call has none.
    pub fn local_store_failure(&self) -> Option<&GraphError> {
        self.local_store_failure.as_ref()
    }

    /// Whether this call may run `op`: ordinary local store failures can
    /// reach only operations with an authority leg, and one that needs
    /// an actor is refused in a call that names none.
    pub(crate) fn admit<T>(&self, op: &OpSpec) -> Result<(), Report<T>> {
        if !op.authority_leg
            && let Some(error) = self.local_store_failure()
        {
            return Err(Report::refused(error.kind, *error.diagnostic.clone()));
        }
        if self.actor.is_some() || !op.needs_actor {
            return Ok(());
        }
        Err(Report::refused(
            ErrorKind::Usage,
            Diagnostic::error(
                Code::UsageInvalidArguments,
                format!("a call names no actor, and `{}` needs one", op.name),
            )
            .with_hint(match &self.inputs.no_actor_hint {
                Some(why) => {
                    format!(
                        "name the actor the call acts as, or set the caller's MDKG_ACTOR; {why}"
                    )
                }
                None => "name the actor the call acts as, or set the caller's MDKG_ACTOR".into(),
            }),
        ))
    }

    /// The process the call's turn checks judge.
    pub fn caller(&self) -> Option<&Caller> {
        self.ctx.caller()
    }

    /// The program that links the kernel, as its host described it.
    pub(crate) fn host(&self) -> &Host {
        &self.host
    }

    /// The build of the program that links the kernel, as its host gave it
    /// ([`crate::Options::build`]).
    pub fn build(&self) -> &mdkg_session::builds::Build {
        &self.host.build
    }

    /// Whether the call's graph is its checkout's or the clone's graph ref
    /// ([`Graph::mode`]); a folder call, with no graph opened, is
    /// `api.unsupported`.
    pub fn mode(&self) -> Result<crate::Mode, GraphError> {
        self.graph().map(|graph| graph.mode)
    }

    /// The interface the call came through ([`Graph::call_via`]).
    pub fn transport(&self) -> Transport {
        self.ctx.transport
    }

    /// The idempotency key the call's request named: a write that's sent
    /// again with the same key is the same write (serve's
    /// `Idempotency-Key`).
    pub fn idempotency_key(&self) -> Option<&str> {
        self.ctx.idempotency_key.as_deref()
    }

    /// Runs `op` on `request`: its one implementation, or `api.unsupported`
    /// while its family still runs as its CLI command. Every interface runs
    /// an operation through here.
    ///
    /// A read-only graph's call runs with store writes forbidden on this
    /// thread (`OpenOptions::read_only`), and its report carries a
    /// `store.side_file_created` warning for each side file this graph's
    /// strict reads saw appear, since the graph opened or its last call.
    ///
    /// A graph operation in a folder call is refused (`api.unsupported`)
    /// before it runs. A folder operation runs in a graph call too, with the
    /// graph's root as its folder. A folder operation runs under the call's
    /// explicit input scope ([`CallInputs::scope`]).
    ///
    /// `op` names the operation: its row, handler and admission rules are
    /// the registry's (the kernel's operations, then the host's launcher
    /// operations, [`crate::Options::launcher_ops`]), never a caller's, and
    /// a name no row has is refused (`api.unsupported`).
    pub fn run(&self, op: &str, request: &Request) -> Report {
        self.run_in(op, request, None).0
    }

    /// [`run`](Self::run), with a linked host's typed request when
    /// `typed`, and the typed reply its handler left.
    fn run_in(
        &self,
        name: &str,
        request: &Request,
        typed: Option<Typed>,
    ) -> (Report, Option<Held>) {
        let Some(op) = self.row(name) else {
            return (unregistered(name), None);
        };
        let mut reply = None;
        let before = mdkg_coord_sqlite::wake::ring_failures_here();
        let mut report = self.with_snapshot(op, || {
            if let Err(refused) = self.judged(op, request, typed.is_some()) {
                return refused;
            }
            if let Err(refused) = self.fits(op) {
                return refused;
            }
            self.guarded(|| match op.handler {
                Some(handler) => match self.admit(op).and_then(|()| self.acts(op)) {
                    Ok(()) => {
                        let (report, left) = crate::op::invoke(self, op, typed, || {
                            handler.call(&self.ctx, self, request)
                        });
                        reply = left;
                        report
                    }
                    Err(refused) => refused,
                },
                None => unsupported(op),
            })
        });
        crate::wake::report_failures(before, &mut report.diagnostics);
        (report, reply)
    }

    /// The registry's row named `name`: the kernel's, else the host's
    /// launcher's ([`crate::Options::launcher_ops`]).
    pub(crate) fn row(&self, name: &str) -> Option<&'static OpSpec> {
        crate::registry::find(name)
            .or_else(|| self.host.launcher_ops.iter().find(|op| op.name == name))
    }

    /// Runs `op` as `f`, with the graph's snapshot store (the read-only
    /// store its snapshot open's check opened) for `op`'s handler when
    /// `op` is an operation opened that way. Whatever the operation, it
    /// takes the store from the graph, so only the first operation after
    /// the open can read through it: one that runs before (a claim that
    /// creates the store, say) leaves the next to open its own. Whatever
    /// the handler didn't take is closed when `op` ends.
    fn with_snapshot<T>(&self, op: &OpSpec, f: impl FnOnce() -> T) -> T {
        let CallScope::Graph(graph) = &self.scope else {
            return f();
        };
        let taken = graph.take_snapshot();
        if op.store_opening == mdkg_ops::registry::StoreOpening::Snapshot {
            *self.snapshot.lock().unwrap_or_else(PoisonError::into_inner) = taken;
        }
        let out = f();
        self.snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        out
    }

    /// The store at `path` the graph's snapshot open's check opened, for
    /// the operation it was opened for, once: its handler reads through
    /// it, so the call opens the store once. The outer `None` means there
    /// is none to take, and the handler opens the store itself: another
    /// operation ran first, the check was too long ago, `path` isn't the
    /// graph's store, or the store isn't the one the check found (one was
    /// created where there was none, or it was replaced, or file identity
    /// isn't known here). The inner one, that the check found no store and
    /// there still is none.
    pub(crate) fn take_snapshot(&self, path: &Path) -> Option<Option<Store>> {
        let store = self
            .snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        let CallScope::Graph(graph) = &self.scope else {
            return None;
        };
        if graph.store.as_deref() != Some(path) {
            return None;
        }
        let current = match &store {
            Some(store) => store.still_at(path),
            None => matches!(path.try_exists(), Ok(false)),
        };
        current.then_some(store)
    }

    /// Record upgrade notices from a store opened inside this call's handler.
    pub(crate) fn record_store_notices(&self, store: &Store) {
        self.store_notices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(crate::store::upgrade_notices(store));
    }

    /// Takes the graph's snapshot store or opens read-only without creating,
    /// upgrading, or recovering it (`Ok(None)` when absent).
    pub(crate) fn open_read_only_store(&self) -> Result<Option<Store>, GraphError> {
        self.open_store_for_read()
    }

    pub(crate) fn open_store_for_read(&self) -> Result<Option<Store>, GraphError> {
        let graph = self.graph()?;
        let snap = self.take_snapshot(graph.store()?);
        graph.open_store_for_read(snap)
    }

    /// Runs `read` on a scoped read-only store without creating, upgrading,
    /// recovering, or adding WAL/SHM side files to a cold store (`Ok(None)`
    /// when absent).
    pub(crate) fn with_read_only_store<T>(
        &self,
        read: impl FnMut(&mut Store) -> Result<T, GraphError>,
    ) -> Result<Option<T>, GraphError> {
        let graph = self.graph()?;
        let snap = self.take_snapshot(graph.store()?);
        graph.with_store_for_read(snap, read)
    }

    /// Runs `read` on the store at `path` for a report or a preview: on
    /// the store the snapshot preflight opened for this operation when
    /// there is one ([`Self::take_snapshot`]), else through
    /// [`Store::with_read_only`]. An idle WAL store is read immutably
    /// unless writes are forbidden, when the caller gets `ReadIdleWal`.
    /// `Ok(None)` when there's no store, or no coordinator in the file, as
    /// [`Store::open_read_only`] finds. `read` may run more than once on
    /// contention, so it keeps nothing from an earlier run. A refusal to
    /// open names `root`, as the handlers' own opens did.
    pub(crate) fn read_store_at<T>(
        &self,
        path: &Path,
        root: Option<&Path>,
        mut read: impl FnMut(&mut Store) -> Result<T, GraphError>,
    ) -> Result<Option<T>, GraphError> {
        if let Some(store) = self.take_snapshot(path) {
            return store.map(|mut store| read(&mut store)).transpose();
        }
        // The read's own outcome is the probe's value, so a retry drops a
        // discarded attempt's error with the attempt.
        Store::with_read_only(path, |store| Ok(read(store)))
            .map_err(|e| crate::store::store_error_in(e, root))?
            .transpose()
    }

    /// [`run`](Self::run) for a linked host that holds the typed request
    /// and keeps the typed reply (to print it as text, say): the registry
    /// handler of the operation `op` names is given `req` as its request in
    /// place of a JSON body, and its data is given back unencoded, under the
    /// same snapshot, admission, actor check and guard, since it runs
    /// through `run`. The request and the reply's type go to that one
    /// invocation's handler alone ([`crate::op::invoke`]). A request or
    /// reply type that isn't the handler's own is refused
    /// (`api.unsupported`) before the handler runs, as is an operation
    /// whose family hasn't moved.
    pub fn run_as<Req, Data>(&self, op: &str, req: Req) -> Report<Data>
    where
        Req: Send + 'static,
        Data: Send + 'static,
    {
        let typed = Typed {
            request: Box::new(req),
            data: std::any::TypeId::of::<Data>(),
            refusal: None,
        };
        let request = Request {
            op: self.row(op).map_or("", |row| row.name),
            body: serde_json::Value::Null,
        };
        let (report, reply) = self.run_in(op, &request, Some(typed));
        let Report {
            data,
            diagnostics,
            failure,
            busy,
        } = report;
        // An `op!` handler gives a typed run's data back unencoded; data in
        // the report came from a handler that took no typed request.
        if data.is_some() {
            return mistyped(op, "request");
        }
        let data = match reply.map(|reply| reply.downcast::<Data>()) {
            None => None,
            Some(Ok(data)) => Some(*data),
            Some(Err(_)) => return mistyped(op, "reply"),
        };
        Report {
            data,
            diagnostics,
            failure,
            busy,
        }
    }

    /// Whether the call's actor may run `op`: a reserved name (a human, a
    /// role, a turn, another graph's or the launcher's) runs nothing but
    /// mail, whose operations apply mail's own rules to who acts (a human
    /// reads and acks their own mail, and sends outside agent turns; an
    /// older build's `graph:*` actor still reads its own). A person also
    /// makes ledger ops, under the exact lowercase `human:` and a
    /// well-formed mailbox name, the spelling the ledger classes as a
    /// person; the ledger's own rules refuse them inside a turn where
    /// they're judged. A person also cancels queue items, someone else's
    /// claim included ([`crate::queue::cancel`]), and records a wave's
    /// receipt, which refuses one inside a turn ([`crate::code_main::wave`]).
    /// Session transitions check the person’s request in the handler:
    /// only abandonment outside a turn qualifies.
    pub(crate) fn acts<T>(&self, op: &OpSpec) -> Result<(), Report<T>> {
        let person = crate::actor::is_person(&self.ctx.actor);
        if is_mail(op)
            || (person && (is_ledger(op) || matches!(op.name, "queue.cancel" | "main.wave" | "session.transition")))
            // Config metadata uses no actor. A config change checks its
            // actor itself, only when it writes: a dry run takes no lease
            // and records nothing.
            || matches!(op.name, "config.metadata" | "config.set" | "config.unset")
        {
            return Ok(());
        }
        crate::actor::check_actor(&self.ctx.actor)
            .map_err(|e| Report::refused(ErrorKind::Usage, *e.diagnostic))
    }

    /// Whether a turn check can judge the call where `op` needs one
    /// ([`unidentified_person_refusal`]): refused before the handler when
    /// the interface couldn't identify the caller's process.
    fn judged<T>(&self, op: &OpSpec, request: &Request, typed: bool) -> Result<(), Report<T>> {
        if !self.inputs.caller_unidentified {
            return Ok(());
        }
        let body = (!typed).then_some(&request.body);
        match unidentified_person_refusal(op, &self.ctx.actor, body) {
            Some(refusal) => Err(Report::refused(ErrorKind::Usage, refusal)),
            None => Ok(()),
        }
    }

    /// The refusal of a graph operation in a folder call.
    pub(crate) fn fits<T>(&self, op: &OpSpec) -> Result<(), Report<T>> {
        if op.scope == Scope::Graph {
            self.graph()
                .map_err(|e| Report::refused(e.kind, *e.diagnostic))?;
        }
        Ok(())
    }

    /// `f` under the call's read-only switch, and the side files its reads
    /// saw appear as warnings on its report. A folder operation runs under
    /// the call's worktree trust. The records `f` appends name the call's
    /// actor and carry its trace ([`Call::with_traceparent`]), never this
    /// process's.
    fn guarded<Data>(&self, f: impl FnOnce() -> Report<Data>) -> Report<Data> {
        let switch = self.switch();
        let (actor, trace) = (&self.ctx.actor, self.traceparent.as_deref());
        let f = || mdkg_coord_sqlite::log::with_call_record(actor, trace, f);
        let mut report = self.inputs.scope(|| switch.guarded(f));
        report.diagnostics.extend(std::mem::take(
            &mut *self
                .store_notices
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        ));
        if let CallScope::Graph(graph) = &self.scope {
            report.diagnostics.extend(graph.take_open_notices());
        }
        report.diagnostics.extend(side_file_warnings(switch));
        report
    }

    /// Opens the subscription `request` asks of the stream operation `op`:
    /// its one implementation, in its JSON form, or `api.unsupported` while
    /// its family still runs as its CLI command. Every interface opens a
    /// stream through here.
    ///
    /// It opens under the graph's write switch, as [`Call::run`] runs, and
    /// the subscription reads and waits under it too.
    ///
    /// `op` names the operation, whose row is the registry's, as for
    /// [`Call::run`].
    pub fn stream(&self, op: &str, request: &Request) -> Opened {
        self.stream_in(op, request, None).0
    }

    /// [`stream`](Self::stream), with a linked host's typed request when
    /// `typed`, and the typed subscription or refusal data its handler
    /// left ([`Call::stream_as`]).
    pub(crate) fn stream_in(
        &self,
        name: &str,
        request: &Request,
        typed: Option<Typed>,
    ) -> (Opened, Option<Held>) {
        let Some(op) = self.row(name) else {
            return (Err(unregistered(name)), None);
        };
        if let Err(refused) = self.fits(op) {
            return (Err(refused), None);
        }
        let mut reply = None;
        let opened = self.inputs.scope(|| {
            self.switch().guarded(|| match op.stream {
                Some(stream) => {
                    self.admit(op)?;
                    self.acts(op)?;
                    let (opened, left) = crate::op::invoke(self, op, typed, || {
                        stream.call(&self.ctx, self, request)
                    });
                    reply = left;
                    opened
                }
                None => Err(unsupported(op)),
            })
        });
        (opened, reply)
    }
}

/// Whether `op` is mail's: a `msg` or `channel` operation.
fn is_mail(op: &OpSpec) -> bool {
    matches!(op.cli.first(), Some(&"msg" | &"channel"))
}

/// The refusal of a person's (any spelling of `human:`) `op` from a caller
/// whose process the interface couldn't identify
/// ([`CallInputs::caller_unidentified`]: serve's loopback), the one rule for
/// it. A person is refused inside a turn, and no turn check can judge such a
/// caller, so a person makes no ledger write there (an `entry` write, or
/// `done` with a `residual`) and sends no mail (`msg send`): those come from
/// the CLI, or over serve's socket, whose peer check judges the caller.
/// `body` is the request; `None`, a typed one, can't be read for its
/// residual, so a typed `done` is refused too (no interface sends one).
/// `None` when `op` isn't refused for it.
pub fn unidentified_person_refusal(
    op: &OpSpec,
    actor: &str,
    body: Option<&serde_json::Value>,
) -> Option<Diagnostic> {
    if !crate::actor::has_person_prefix(actor) {
        return None;
    }
    let residual = || body.is_none_or(|b| b.get("residual").is_some_and(|r| !r.is_null()));
    let (message, hint) = if (op.name.starts_with("entry.") && op.kind == Kind::Write)
        || (op.name == "node.done" && residual())
    {
        (
            "a person's ledger operations aren't served on loopback",
            "make them over the local socket or with the mdkg CLI",
        )
    } else if op.name == "session.transition" {
        (
            "a person's abandonment requires an identifiable caller",
            "use the local socket or the mdkg CLI outside a turn",
        )
    } else if op.name == "msg.send" {
        (
            "a person's mail isn't sent on loopback",
            "send it over the local socket or with the mdkg CLI",
        )
    } else {
        return None;
    };
    Some(Diagnostic::error(Code::ApiActorNotAllowed, message).with_hint(hint))
}

/// Whether `op` is one of the ledger's (`entry <verb>`), or `done`, whose
/// `--residual` a person records (its handler refuses a person's `done`
/// without one, as the CLI's gate did).
fn is_ledger(op: &OpSpec) -> bool {
    op.cli.first() == Some(&"entry") || op.name == "node.done"
}

/// A `store.side_file_created` warning for each side file the graph's or
/// folder's strict reads saw appear since they were last reported, taken.
pub(crate) fn side_file_warnings(switch: &Switch) -> Vec<Diagnostic> {
    switch
        .take_side_files()
        .into_iter()
        .map(|(store, end)| {
            Diagnostic::warning(
                Code::StoreSideFileCreated,
                format!(
                    "the coordinator store's {end} was made by a read-only read: the last \
                     process holding {} closed it just before the read opened it; nothing \
                     was written to the store",
                    store.display()
                ),
            )
        })
        .collect()
}

/// Warnings raised by legacy CLI reads outside the call's store guard.
pub fn take_process_side_file_warnings() -> Vec<Diagnostic> {
    mdkg_coord_sqlite::take_side_files_created()
        .into_iter()
        .map(|(store, end)| {
            Diagnostic::warning(
                Code::StoreSideFileCreated,
                format!(
                    "the coordinator store's {end} was made by this --read-only read: the last \
                     process holding {} closed it just before the read opened it",
                    store.display()
                ),
            )
            .with_hint("nothing was written to the store; the file is left for its next writer")
        })
        .collect()
}

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call")
            .field("ctx", &self.ctx)
            .field("folder", &self.folder())
            .finish()
    }
}

/// A handler is given the call it runs in as its graph, so the typed form
/// gets the call back ([`crate::op!`]).
impl GraphRef for Call {
    fn root(&self) -> &Path {
        self.folder()
    }

    /// A folder call's is `None`: it opens no store.
    fn store_path(&self) -> Option<&Path> {
        match &self.scope {
            CallScope::Graph(graph) => graph.store.as_deref(),
            CallScope::Folder(_) => None,
        }
    }

    fn read_only(&self) -> bool {
        self.switch().read_only()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The refusal of a typed run whose `what` (request or reply) isn't the
/// type the registry handler of the operation `name` takes or gives.
pub(crate) fn mistyped<T>(name: &str, what: &str) -> Report<T> {
    Report::refused(
        ErrorKind::Usage,
        Diagnostic::error(
            Code::ApiUnsupported,
            format!("`{name}` was run with a {what} type that isn't its registry handler's"),
        ),
    )
}

/// The refusal of an operation no registry row names.
fn unregistered<T>(name: &str) -> Report<T> {
    Report::refused(
        ErrorKind::Usage,
        Diagnostic::error(
            Code::ApiUnsupported,
            format!("`{name}` isn't an operation in this kernel's registry"),
        ),
    )
}

/// The refusal for an operation the library doesn't run yet.
fn unsupported<T>(op: &OpSpec) -> Report<T> {
    Report::refused(
        ErrorKind::Usage,
        Diagnostic::error(
            Code::ApiUnsupported,
            format!(
                "`{}` isn't in the kernel's library yet; run it as its CLI command",
                op.cli.join(" ")
            ),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{is_ledger, is_mail};

    #[test]
    fn the_ledger_ops_are_the_entry_family_and_done() {
        let op = |name| crate::registry::find(name).unwrap();
        for name in ["entry.add", "entry.list", "entry.residual", "node.done"] {
            assert!(is_ledger(op(name)), "{name}");
            assert!(!is_mail(op(name)), "{name}");
        }
        for name in ["msg.send", "goal.current", "node.new"] {
            assert!(!is_ledger(op(name)), "{name}");
        }
    }

    /// A read whose first attempt failed and was discarded (a
    /// writer woke the store during it) gives the retry's outcome. The
    /// writer here also empties the store, so the retry finds no
    /// coordinator in it: `Ok(None)`, never the discarded attempt's error.
    #[test]
    fn a_discarded_reads_error_goes_with_its_attempt() {
        use std::path::Path;
        let dir =
            std::env::temp_dir().join(format!("mdkg-api-b3-f3-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(
            dir.join(".mdkg/config.json"),
            r#"{"schema_version":3,"format_version":"0.7","graph_id":"0192f3a0-0000-7000-8000-0000000000b3","workspaces":{"root":{"path":".","enabled":true,"mdkg_dir":".mdkg"}}}"#,
        )
        .unwrap();
        crate::test_git::init(&dir, "main");
        let dir = std::fs::canonicalize(dir).unwrap();
        let graph = crate::Kernel::new(crate::Options::default())
            .open(&dir, crate::OpenOptions::default())
            .unwrap();
        let call = graph.call(crate::Caller::this_process()).unwrap();
        let store = dir.join("other.sqlite");
        drop(mdkg_coord_sqlite::Store::open(&store, 1000).unwrap());
        let sides = |path: &Path| {
            ["-wal", "-shm"].map(|end| {
                let mut side = path.as_os_str().to_owned();
                side.push(end);
                Path::new(&side).exists()
            })
        };
        assert_eq!(sides(&store), [false, false], "an idle store");
        let mut writer = None;
        let mut attempts = 0;
        let read = call.read_store_at(&store, None, |_| {
            attempts += 1;
            let conn = rusqlite::Connection::open(&store).unwrap();
            conn.execute_batch(
                "PRAGMA writable_schema = ON; DELETE FROM sqlite_master; \
                 PRAGMA writable_schema = OFF;",
            )
            .unwrap();
            writer = Some(conn);
            Err::<(), _>(crate::GraphError::usage(
                mdkg_format::Code::UsageInvalidArguments,
                "the first attempt's error",
            ))
        });
        assert_eq!(attempts, 1, "the retry found no coordinator to read");
        assert!(matches!(read, Ok(None)), "the retry's outcome: {read:?}");
        drop(writer);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn caller_path_buf_preserves_non_utf8_bytes_without_fs_io() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        use std::path::{Path, PathBuf};
        let base = PathBuf::from(OsStr::from_bytes(b"/tmp/caller-\xfe-dir"));
        let rel = Path::new(OsStr::from_bytes(b"sub/literal-\xff-body.md"));
        let caller = crate::Caller {
            cwd: Some(base.clone()),
            ..crate::Caller::this_process()
        };
        let call = crate::Kernel::new(crate::Options::default())
            .at(Path::new("."), crate::OpenOptions::default())
            .unwrap()
            .call(caller)
            .unwrap();
        let resolved = call.caller_path_buf(rel).unwrap();
        assert_eq!(resolved, base.join(rel));
        assert_eq!(
            resolved.file_name().unwrap().as_bytes(),
            b"literal-\xff-body.md"
        );
    }
}
