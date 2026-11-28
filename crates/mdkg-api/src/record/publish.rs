//! Graph-ref mode's write path (edd-01a18867, "Worktree-free writes"):
//! the exclusive graph lock and the replay of a crashed writer's intents,
//! a write session in the graph cache, then prepare, record and publish.
//!
//! What the caller supplies that the kernel doesn't read for itself (its
//! write faults, where notices go, a lease length) arrives in [`Effects`],
//! never from this process's environment or a global.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mdkg_coord::Scope;
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::git as raw;
use mdkg_format::Diagnostic;
use mdkg_graph::GraphError;
use mdkg_graph::cache::{self, Cache, Drift, DriftKind};
use mdkg_graph::graphref;
use mdkg_graph::intent::{Intent, Journal, Replayed};
use mdkg_graph::refwrite::{self, GraphLock, LockKind, Prepared, Receipt, RefWriter};

use crate::leases::graph::{
    RefMode, from_ref, from_write, graph_error, graph_info, graph_warning, hand_edit_hint,
    unclassified_hint,
};
use crate::store::{store_error, store_error_in, unreachable_store};

/// What a write session's caller supplies: its write fault steps, the
/// notices the session raises, and the lease length of a coordinator store
/// the session opens itself.
pub struct Effects<'a> {
    /// The caller's write fault steps (`session`, `prepared`, `recorded`,
    /// `published`): an injected failure, in debug builds only.
    pub fault: &'a dyn Fn(&str) -> Result<(), GraphError>,
    /// Notices raised (a replay's outcome, files set aside), once each,
    /// for the caller's report.
    pub notices: Vec<Diagnostic>,
    /// The lease length of a store the session opens itself.
    pub lease_ttl_ms: u64,
    /// The caller's publish request ids ([`RequestIds`]), whose next one
    /// is taken only when a write reaches its publish.
    pub requests: RequestIds,
    /// The caller's clock, in milliseconds since the Unix epoch, for a
    /// check that reads the time when it runs.
    pub clock: &'a dyn Fn() -> u64,
    /// The caller's own session (`MDKG_SESSION`, from the call): a write
    /// never uses, renews or settles a lease another session holds
    /// (LEASESESSION).
    pub session: Option<String>,
}

/// A command's publish request ids: its own id (`--request-id`, else one
/// minted at its first publish), and how many publishes it has made. A
/// command that publishes more than once (`done --checkpoint` creates,
/// then settles) suffixes the later ones, so a rerun with the same id
/// finds each of them (R41).
#[derive(Debug, Clone, Default)]
pub struct RequestIds {
    id: Option<String>,
    publishes: u32,
}

impl RequestIds {
    /// The ids as a command left them: its id and how many it has used.
    pub fn new(id: Option<String>, publishes: u32) -> Self {
        Self { id, publishes }
    }

    /// Sets the command's request id (`--request-id`), its publishes not
    /// yet counted.
    pub fn set(&mut self, id: Option<String>) {
        *self = Self { id, publishes: 0 };
    }

    /// The request id of the next publish: the command's id for its
    /// first, then `<id>-2`, `<id>-3`; minted once when none was given.
    pub fn next_id(&mut self) -> String {
        let base = self
            .id
            .get_or_insert_with(|| mdkg_format::Uuid7::now().to_string())
            .clone();
        self.publishes += 1;
        if self.publishes == 1 {
            base
        } else {
            format!("{base}-{}", self.publishes)
        }
    }

    /// The command's id and how many publishes it has made, for a caller
    /// that keeps them between calls.
    pub fn parts(&self) -> (Option<String>, u32) {
        (self.id.clone(), self.publishes)
    }
}

impl std::fmt::Debug for Effects<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Effects")
            .field("notices", &self.notices)
            .field("lease_ttl_ms", &self.lease_ttl_ms)
            .field("requests", &self.requests)
            .finish_non_exhaustive()
    }
}

impl Effects<'_> {
    /// Adds a notice, once (a session that finds the same thing twice says
    /// so once).
    pub(crate) fn notice(&mut self, d: Diagnostic) {
        if !self.notices.contains(&d) {
            self.notices.push(d);
        }
    }

    /// The caller's fault at `step`.
    fn fault(&self, step: &str) -> Result<(), GraphError> {
        (self.fault)(step)
    }
}

fn io_error(e: io::Error) -> GraphError {
    graph_error("graph.io", e.to_string())
}

/// What binding a ref-mode clone's command to its graph ref reads before
/// it touches the cache ([`resolve`]): the graph ref, the checkout's top,
/// the tip, the graph-owned folders and the graph id.
#[derive(Debug)]
pub struct Resolved {
    pub graph: graphref::GraphRef,
    pub top: PathBuf,
    pub tip: String,
    pub paths: Vec<String>,
    pub graph_id: String,
    pub config: mdkg_graph::Config,
}

/// [`bind`]'s reads, which write nothing: `None` in checkout mode. A read
/// that writes nothing binds through [`read_only_files`] instead.
pub fn resolve(repo_top: &Path, checkout: &Path) -> Result<Option<Resolved>, GraphError> {
    let Ok(common) = raw::common_dir(repo_top) else {
        return Ok(None);
    };
    if !names_graph_ref(&common) {
        return Ok(None);
    }
    let Some(graph) = graphref::resolve(checkout).map_err(from_ref)? else {
        return Ok(None);
    };
    refuse_migrating(&graph)?;
    let top = raw::toplevel(checkout).map_err(io_error)?;
    let tip = graphref::tip(&top, &graph).map_err(from_ref)?;
    resolved(graph, top, tip)
}

/// [`resolve`] for a caller that already has the checkout's top folder
/// and its git common folder (an opened graph): the graph ref's tip is
/// read from its loose or packed ref with no git process, and git reads
/// it only for a ref that file can't answer (a reftable), so a linked
/// host's read starts no git.
pub fn resolve_at(top: &Path, common: &Path) -> Result<Option<Resolved>, GraphError> {
    if !names_graph_ref(common) {
        return Ok(None);
    }
    let Some(graph) = graphref::resolve(top).map_err(from_ref)? else {
        return Ok(None);
    };
    refuse_migrating(&graph)?;
    let tip = match cache::graph_ref_tip(&graph.common, &graph.name) {
        Some(tip) => tip,
        None => graphref::tip(top, &graph).map_err(from_ref)?,
    };
    resolved(graph, top.to_path_buf(), tip)
}

fn refuse_migrating(graph: &graphref::GraphRef) -> Result<(), GraphError> {
    let Some(step) = migrating(&graph.common) else {
        return Ok(());
    };
    Err(graph_error(
        "graph.migrating",
        format!("a migration to the graph ref is part-way through (step {step})"),
    )
    .with_hint(format!(
        "run `{} install` to finish it",
        mdkg_format::program::BIN
    )))
}

/// The graph at `tip`: its graph-owned folders, config and graph id,
/// checked against the clone's.
fn resolved(
    graph: graphref::GraphRef,
    top: PathBuf,
    tip: String,
) -> Result<Option<Resolved>, GraphError> {
    // Ref mode keeps the root graph at `.mdkg` (#16095, orchestrator #19410).
    crate::config::root_graph_folder(&top, &graph, Some(&tip))?;
    // Only the config and graph id are used here: an agent definition is
    // checked by the entry gate's full read where a command needs it, and
    // never blocks coordination (orchestrator #15706).
    let authority = graphref::config_at(&top, &tip).map_err(from_ref)?;
    graph
        .check_identity(&authority.graph_id)
        .map_err(from_ref)?;
    let config = mdkg_graph::config::from_snapshot(authority.config)?;
    let paths = graphref::graph_paths(&config).map_err(from_ref)?;
    Ok(Some(Resolved {
        graph,
        top,
        tip,
        paths,
        graph_id: authority.graph_id,
        config,
    }))
}

/// What a read that writes nothing reads in a ref-mode clone
/// ([`read_only_files`]): the graph cache when it is current, else the
/// graph ref's tip itself.
#[derive(Debug)]
pub enum ReadOnlyFiles {
    /// The cache, at the tip, idle and as its manifest records it, with
    /// the shared graph lock taken read-only on the lock file a writer
    /// made: hold it while the cache is read.
    Cache { mode: Arc<RefMode>, lock: GraphLock },
    /// The graph ref's tip, to be read from its committed tree: the cache
    /// is behind it, absent, or not as its manifest records it, an intent
    /// or a write session is pending, or a writer holds the graph.
    Tip {
        resolved: Box<Resolved>,
        /// The commit the cache holds, when there's one.
        cache: Option<String>,
        /// Graph write intents awaiting replay, left for a writer.
        pending: usize,
    },
}

/// What a read that writes nothing in the clone reads (READONLYREADS,
/// LINKEDTIPREAD), for every interface: the CLI's `--read-only` and a
/// linked host's read-only binding (`Graph::bind_tip_files`). `None` in
/// checkout mode. It refreshes no cache, replays no intent, creates no
/// lock file and makes, re-modes or syncs no folder, and never waits: a
/// cache that isn't current at the tip (or a writer holding the graph)
/// makes it the tip. `top` is the checkout's top folder and `common` its
/// git common folder; nothing here starts git unless the graph ref is
/// one only git can read (a reftable).
pub fn read_only_files(top: &Path, common: &Path) -> Result<Option<ReadOnlyFiles>, GraphError> {
    if !names_graph_ref(common) {
        return Ok(None);
    }
    if let Some(current) = Cache::current_read_only(common) {
        // A cache whose folders differ from the tip's config is read at
        // the tip instead; any other refusal is the tip's own, below.
        if let Ok((mode, lock)) = RefMode::from_current(top, current) {
            return Ok(Some(ReadOnlyFiles::Cache { mode, lock }));
        }
    }
    let Some(resolved) = resolve_at(top, common)? else {
        return Ok(None);
    };
    let pending = mdkg_graph::intent::pending_count_read_only(common).map_err(io_error)?;
    let cache = Cache::open_read_only(top)
        .and_then(|c| c.manifest())
        .ok()
        .flatten()
        .map(|m| m.commit);
    Ok(Some(ReadOnlyFiles::Tip {
        resolved: Box::new(resolved),
        cache,
        pending,
    }))
}

/// Binds a command to the graph ref when the clone at `repo_top` (opened
/// from `checkout`) is in ref mode, and returns the binding, whose root
/// is the graph cache; `None` in checkout mode. Refuses a missing,
/// symbolic or checked-out graph ref, a migration part-way through, and a
/// tip whose graph id this clone doesn't record. A cache at the tip, with
/// nothing to replay or end, is kept under the shared lock; anything else
/// takes the exclusive one, replays pending intents and brings the cache
/// to the tip (rescuing hand edits first). `lock` takes the graph lock of
/// a kind, by a deadline 5 seconds from the start of the wait (a status
/// read gives up then; a write waits as the writer's lock waits).
/// `status` is a status read's binding, which never replays.
/// `open_store` opens the coordinator store a catch-up's replay records
/// against, under the caller's own store policy (its upgrade switch); with
/// none, a replay opens it as this process's commands do.
/// `inputs` supplies explicit Git config and holds the refreshed cache
/// under a shared lock for the call.
pub fn bind(
    repo_top: &Path,
    checkout: &Path,
    status: bool,
    lock: &dyn Fn(&RefWriter, LockKind, std::time::Instant) -> Result<GraphLock, GraphError>,
    open_store: Option<&dyn Fn() -> Result<Store, GraphError>>,
    fx: &mut Effects<'_>,
    inputs: Option<&crate::CallInputs>,
) -> Result<Option<Arc<RefMode>>, GraphError> {
    let Some(Resolved {
        graph,
        top,
        tip,
        paths,
        graph_id,
        ..
    }) = resolve(repo_top, checkout)?
    else {
        return Ok(None);
    };
    let cache = Cache::open(&top).map_err(from_write)?;
    let mode = Arc::new(RefMode {
        graph,
        checkout: top,
        cache,
        paths,
        graph_id,
        commit: Mutex::new(String::new()),
        shared: Mutex::new(None),
    });
    // The binding's writer starts no git and reads no environment; a
    // replay checks the graph ref can be written before it moves a ref.
    let mut writer = mode.binder()?;
    if let Some(inputs) = inputs {
        writer = writer.for_call_replay(inputs.git_config_files.as_deref().unwrap_or_default());
    }
    // A cache at the tip, with nothing to replay or end, is read under the
    // shared lock; anything else takes the exclusive one to catch up.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let shared = lock(&writer, LockKind::Shared, deadline)?;
    let pending = Journal::open(&mode.graph.common)
        .and_then(|j| j.pending())
        .map_err(io_error)?;
    let current = mode
        .cache
        .manifest()
        .map_err(from_write)?
        .is_some_and(|m| m.commit == tip && m.paths == sorted(&mode.paths))
        && mode.cache.session_record().map_err(from_write)?.is_none()
        && pending.is_empty()
        && mode.cache.verify().map_err(from_write)?;
    if current {
        mode.set_commit(&tip);
        if let Ok(mut s) = mode.shared.lock() {
            *s = Some(shared);
        }
    } else {
        drop(shared);
        {
            let exclusive = lock(&writer, LockKind::Exclusive, deadline)?;
            let mut store = open_store.map(|open| open()).transpose()?;
            catch_up(&mode, &writer, &exclusive, store.as_mut(), status, fx)?;
        }
        if inputs.is_some() {
            // A writer may have refreshed the cache before we acquired
            // this lock. Read its manifest and files only under the lock.
            let shared = lock(&writer, LockKind::Shared, deadline)?;
            let manifest = mode.cache.manifest().map_err(from_write)?.ok_or_else(|| {
                graph_error("graph.cache_edit", "the refreshed cache has no manifest")
            })?;
            mode.set_commit(&manifest.commit);
            *mode.shared.lock().unwrap_or_else(|e| e.into_inner()) = Some(shared);
        }
    }
    Ok(Some(mode))
}

/// The graph lock of `kind`, as a writer takes it: [`bind`]'s `lock` for a
/// binding that isn't a status read's.
pub fn writer_lock(
    writer: &RefWriter,
    kind: LockKind,
    _deadline: std::time::Instant,
) -> Result<GraphLock, GraphError> {
    writer.lock(kind).map_err(from_write)
}

/// Whether the common config file sets `mdkg.graph.ref` (includes never
/// followed: the key lives in that file only). A file git can't read
/// counts as naming one, so the full resolve reports why.
fn names_graph_ref(common: &Path) -> bool {
    mdkg_git::own_config_value(common, "mdkg.graph.ref").map_or(true, |value| value.is_some())
}

fn sorted(paths: &[String]) -> Vec<String> {
    let mut p = paths.to_vec();
    p.sort();
    p
}

/// `mdkg.graph.migrating`, read from the common config.
fn migrating(common: &Path) -> Option<String> {
    mdkg_git::own_config_value(common, "mdkg.graph.migrating")
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Under the exclusive lock: replays pending intents, then brings the
/// cache to the tip, reporting what each step found. `store` is the
/// command's store when it has one open; otherwise one is opened only if
/// an intent is pending.
pub fn catch_up(
    mode: &RefMode,
    writer: &RefWriter,
    lock: &GraphLock,
    store: Option<&mut Store>,
    status: bool,
    fx: &mut Effects<'_>,
) -> Result<String, GraphError> {
    let journal = Journal::open(&mode.graph.common).map_err(io_error)?;
    let pending = journal.pending().map_err(io_error)?;
    if status && !pending.is_empty() {
        // Replay only needs the coordinator's reservations. Inspect them
        // through a reader, even while a real writer owns the WAL lock.
        let path = raw::store_path(&mode.checkout).map_err(io_error)?;
        unreachable_store(&path)?;
        let store =
            Store::open_read_only(&path).map_err(|e| store_error_in(e, Some(&mode.checkout)))?;
        let mut reserved = 0;
        for intent in &pending {
            let recorded = match &store {
                Some(store) => recorded(store, intent)?,
                None => intent.leases.is_empty(),
            };
            if recorded {
                reserved += 1;
            }
        }
        return Err(
            graph_error(
                "graph.intents",
                format!(
                    "{} graph write intent(s) await replay ({reserved} recorded); status left them pending",
                    pending.len()
                ),
            )
            .with_hint(format!(
                "run `{} renew` to recover the graph, then retry status",
                mdkg_format::program::BIN
            )),
        );
    }
    let mut published: BTreeSet<String> = BTreeSet::new();
    if !pending.is_empty() {
        let mut opened;
        let store = match store {
            Some(s) => s,
            None => {
                opened =
                    Store::open_for_repo(&mode.checkout, fx.lease_ttl_ms).map_err(store_error)?;
                &mut opened
            }
        };
        let replayed = journal
            .replay(writer, lock, |intent| recorded(store, intent))
            .map_err(from_write)?;
        for r in replayed {
            report_replay(&journal, &r, fx);
            if let Replayed::Published { id, .. } = r {
                published.insert(id);
            }
        }
    }
    let tip = graphref::tip(&mode.checkout, &mode.graph).map_err(from_ref)?;
    let refreshed = mode
        .cache
        .refresh(lock, &tip, &mode.paths)
        .map_err(from_write)?;
    if !refreshed.drift.is_empty()
        && let Some(folder) = &refreshed.rescued
    {
        let named: BTreeSet<&str> = refreshed
            .session
            .iter()
            .flat_map(|s| s.record.paths.iter().map(String::as_str))
            .collect();
        let edited: Vec<&str> = refreshed
            .drift
            .iter()
            .map(|d| d.path.as_str())
            .filter(|p| !named.contains(p))
            .collect();
        fx.notice(
            graph_warning(
                "graph.cache_edit",
                format!(
                    "the graph cache held edits that no write session made ({}); they were \
                     set aside and the cache rebuilt",
                    edited.join(", ")
                ),
            )
            .with_hint(hand_edit_hint(Some(folder))),
        );
    }
    if let Some(ended) = &refreshed.session {
        report_aside(
            &cache::SetAside {
                unclassified: ended.unclassified.clone(),
            },
            fx,
        );
    }
    if let Some(ended) = refreshed.session
        && !published.contains(&ended.record.id)
    {
        fx.notice(
            graph_warning(
                "graph.session_discarded",
                format!(
                    "`{}` (request {}) didn't finish, so nothing it changed was published",
                    ended.record.op, ended.record.id
                ),
            )
            .with_hint("run the command again"),
        );
    }
    mode.set_commit(&tip);
    Ok(tip)
}

/// Whether the store recorded a changeset whose source is the intent's
/// prepared commit: the reservation a replay publishes.
///
/// A write that holds no lease (an anchor) has no store reservation: its
/// journaled intent is the commit point, so replay publishes it (Terra
/// #10293).
fn recorded(store: &Store, intent: &Intent) -> Result<bool, GraphError> {
    if intent.leases.is_empty() {
        return Ok(true);
    }
    let state = store.coordinator().map_err(store_error)?;
    let commit = &intent.prepared.commit;
    Ok(state
        .changesets()
        .any(|c| c.source.as_ref().is_some_and(|s| &s.commit == commit)))
}

/// Replays this clone's pending graph write intents under `lock` (R13),
/// for graph sync before it moves the local graph (Terra #18237), as a
/// command's catch-up does: the store is opened only when an intent is
/// pending, and what each replay did is reported.
pub fn replay_intents(
    checkout: &Path,
    writer: &RefWriter,
    lock: &GraphLock,
    fx: &mut Effects<'_>,
) -> Result<(), GraphError> {
    let journal = Journal::open(writer.common()).map_err(io_error)?;
    if journal.pending().map_err(io_error)?.is_empty() {
        return Ok(());
    }
    let store = Store::open_for_repo(checkout, fx.lease_ttl_ms).map_err(store_error)?;
    let replayed = journal
        .replay(writer, lock, |intent| recorded(&store, intent))
        .map_err(from_write)?;
    let failed = replayed
        .iter()
        .filter(|r| matches!(r, Replayed::Failed { .. }))
        .count();
    for r in &replayed {
        report_replay(&journal, r, fx);
    }
    // A write that couldn't be replayed now is tried again before the
    // graph moves, never left behind a sync's move (Terra #18984).
    if failed > 0 {
        return Err(graph_error(
            "graph.intents",
            format!(
                "{failed} pending graph write(s) couldn't be replayed; the sync waits for them"
            ),
        ));
    }
    Ok(())
}

fn stale_intent_hint(journal: &Journal, id: &str) -> String {
    format!(
        "the prepared request is kept at {} and cannot be published over the newer change; \
         keep it for recovery and inspect the newer graph change",
        journal.dir().join(format!("{id}.json")).display()
    )
}

fn pending_request(common: &Path, id: &str) -> Result<Option<Journal>, GraphError> {
    let journal = Journal::open(common).map_err(io_error)?;
    if journal.load(id).map_err(io_error)?.is_some() {
        Ok(Some(journal))
    } else {
        Ok(None)
    }
}

fn report_replay(journal: &Journal, r: &Replayed, fx: &mut Effects<'_>) {
    let op = |id: &str| {
        journal
            .load(id)
            .ok()
            .flatten()
            .map(|i| i.message)
            .unwrap_or_else(|| "a write".into())
    };
    match r {
        Replayed::Published { id, receipt } => fx.notice(graph_info(
            "graph.intents",
            format!(
                "recovered: published request {id} ({}) as {}",
                op(id),
                &receipt.commit[..receipt.commit.len().min(12)]
            ),
        )),
        Replayed::Discarded { .. } | Replayed::Unpinned { .. } => {}
        Replayed::Stale { id, path } => fx.notice(
            graph_warning(
                "graph.intent_stale",
                format!(
                    "request {id} was recorded but not published, and the graph has changed \
                     {path} since"
                ),
            )
            .with_hint(stale_intent_hint(journal, id)),
        ),
        Replayed::Failed { id, error } => fx.notice(graph_warning(
            "graph.intents",
            format!("request {id} is still pending: {error}"),
        )),
    }
}

/// What a write publishes, besides its files.
#[derive(Debug)]
pub struct Publish {
    /// The commit subject after `mdkg: `, such as `update task-1`.
    pub message: String,
    /// The request's leases, as the store names them.
    pub leases: Vec<String>,
    /// Scopes the op may change: its leased scopes, and files it created.
    pub allowed: Vec<Scope>,
    /// Extra trailers (`done`'s `Mdkg-Settle`).
    pub trailers: Vec<(String, String)>,
}

/// Reports files a session set aside because no write of its own made
/// them (someone else's edit, or a stray of the op's).
/// Where set-aside cache files are, for a hint: the folder escaped, so a
/// name holding a newline can't print a line of its own (orchestrator
/// #15911).
pub fn report_aside(aside: &cache::SetAside, fx: &mut Effects<'_>) {
    for folder in &aside.unclassified {
        fx.notice(
            graph_warning(
                "graph.cache_edit",
                "graph cache files no write session made were set aside, and restored",
            )
            .with_hint(unclassified_hint(folder)),
        );
    }
}

/// An open write session, as the op's edit step sees it.
pub struct Writing<'s, 'c> {
    session: &'s mut cache::Session<'c>,
}

impl std::fmt::Debug for Writing<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writing")
            .field("base", &self.session.base())
            .finish_non_exhaustive()
    }
}

impl Writing<'_, '_> {
    /// Declares a repository-relative graph path before the op writes or
    /// deletes it, so a crash keeps it as an unfinished op, never a hand
    /// edit.
    pub fn declare(&mut self, rel: &str) -> Result<(), GraphError> {
        self.session.will_write(rel).map_err(from_write)
    }

    /// Writes a repository-relative graph path in the session: recorded,
    /// written through a recorded temporary file, and checked at finish.
    pub fn write(&mut self, rel: &str, bytes: &[u8]) -> Result<(), GraphError> {
        self.session.write(rel, bytes).map_err(from_write)
    }

    /// Deletes a repository-relative graph path in the session.
    pub fn delete(&mut self, rel: &str) -> Result<(), GraphError> {
        self.session.delete(rel).map_err(from_write)
    }

    /// The commit the session started from (C).
    pub fn base(&self) -> &str {
        self.session.base()
    }
}

/// What a write came to.
#[derive(Debug)]
pub enum Wrote<T> {
    /// The op ran: its value, and what it published (`None` when it
    /// changed nothing).
    Done(T, Option<Written>),
    /// An earlier run with this request id already published (R41): its
    /// receipt, and nothing more is applied.
    Already(Written),
}

/// The commit an earlier run of request `id` published on the graph ref:
/// the subject's `[<id> <fingerprint>]` marker.
pub fn published_request(mode: &RefMode, id: &str) -> Result<Option<String>, GraphError> {
    let grep = format!("--grep=[{id} ");
    let out = mode
        .git_output(
            &[
                "log",
                "--fixed-strings",
                "--format=%H%x00%s",
                &grep,
                &mode.graph.name,
                "--",
            ],
            None,
        )
        .map_err(io_error)?;
    if !out.status.success() {
        return Err(graph_error(
            "graph.git",
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    let marker = format!(" [{id} ");
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| {
            let (commit, subject) = line.split_once('\0')?;
            let (_, rest) = subject.rsplit_once(&marker)?;
            let fingerprint = rest.strip_suffix(']')?;
            (subject.starts_with("mdkg: ")
                && !fingerprint.is_empty()
                && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| commit.to_owned())
        }))
}

/// The outcome of a published write.
#[derive(Debug, Clone)]
pub struct Written {
    /// The prepared commit: the store's changesets name it.
    pub prepared: String,
    pub receipt: Receipt,
}

/// A refused session: its files are put back, and the error returned,
/// with a hint when they couldn't be.
fn refuse(session: cache::Session<'_>, e: GraphError, fx: &mut Effects<'_>) -> GraphError {
    match session.abort() {
        Ok(aside) => {
            report_aside(&aside, fx);
            e
        }
        Err(undo) => e.with_hint(format!(
            "and the session's files couldn't be restored ({undo}); run `{} renew` to recover them",
            mdkg_format::program::BIN
        )),
    }
}

/// Ref mode's write path (edd-01a18867, steps 1 to 8):
/// 1. the exclusive lock, and replay;
/// 2. refresh to the tip, and observe the graph ref in the store;
/// 3. a write session, in which `edit` makes the op's changes in the cache
///    (declaring each path first) and says what they come to;
/// 4. every touched path must be allowed, or the op is refused
///    (`graph.unleased_edit`) and the stray files rescued;
/// 5. prepare the commit on C, pin it, and journal the intent;
/// 6. `record` the request's changesets in one store transaction, with
///    source `{commit: P, branch: graph.ref}`;
/// 7. publish;
/// 8. finish: the manifest at P, the session closed, the intent gone.
///
/// A failure before 6 commits restores the session's files and leaves
/// nothing behind; after it, the next replay finishes the publish. `None`
/// when the op changed nothing.
pub fn prepare_record_publish<T>(
    mode: &RefMode,
    store: &mut Store,
    request: (&str, &str, &str),
    edit: impl FnOnce(&mut Writing<'_, '_>, &mut Store) -> Result<(Publish, T), GraphError>,
    record: impl FnOnce(&mut Store, &Prepared) -> Result<(), GraphError>,
    fx: &mut Effects<'_>,
) -> Result<Wrote<T>, GraphError> {
    let (id, op, actor) = request;
    let writer = mode.writer()?;
    if let Ok(mut s) = mode.shared.lock() {
        s.take();
    }
    let lock = writer.lock(LockKind::Exclusive).map_err(from_write)?;
    catch_up(mode, &writer, &lock, Some(store), false, fx)?;
    // As `Repo::observe` does: the graph root's `.mdkg` (prefix "").
    store
        .observe_main(&mode.checkout, &mode.graph.name, ".mdkg")
        .map_err(store_error)?;
    // A rerun with the same request id (R41): replay above finished a
    // recorded one; one in the graph's history returns its receipt, and a
    // stale one stays refused until recovered.
    if let Some(commit) = published_request(mode, id)? {
        let head = graphref::tip(&mode.checkout, &mode.graph).map_err(from_ref)?;
        return Ok(Wrote::Already(Written {
            prepared: commit.clone(),
            receipt: Receipt {
                commit,
                head,
                already_applied: true,
                rebuilt: false,
                superseded: false,
                retries: 0,
            },
        }));
    }
    if let Some(journal) = pending_request(&mode.graph.common, id)? {
        return Err(graph_error(
            "graph.intent_stale",
            format!("request {id} is recorded but couldn't be published: the graph changed since"),
        )
        .with_hint(stale_intent_hint(&journal, id)));
    }
    let mut session = mode
        .cache
        .session(&lock, id, op, actor)
        .map_err(from_write)?;
    let (publish, value) = match edit(
        &mut Writing {
            session: &mut session,
        },
        store,
    )
    .and_then(|r| fx.fault("session").map(|()| r))
    {
        Ok(r) => r,
        Err(e) => return Err(refuse(session, e, fx)),
    };
    let touched = match session.touched() {
        Ok(t) => t,
        Err(e) => return Err(refuse(session, from_write(e), fx)),
    };
    if touched.is_empty() {
        let aside = session.abort().map_err(from_write)?;
        report_aside(&aside, fx);
        return Ok(Wrote::Done(value, None));
    }
    let stray: Vec<Drift> = touched
        .iter()
        .filter(|d| {
            !publish
                .allowed
                .iter()
                .any(|s| s.contains(&Scope::new(d.path.as_str())))
        })
        .cloned()
        .collect();
    if !stray.is_empty() {
        let rescued = mode.cache.rescue(&stray).ok().flatten();
        let names: Vec<&str> = stray.iter().map(|d| d.path.as_str()).collect();
        let mut e = graph_error(
            "graph.unleased_edit",
            format!(
                "`{op}` changed graph files outside its leases ({}), so nothing was recorded or \
                 published",
                names.join(", ")
            ),
        );
        if let Some(folder) = rescued {
            e = e.with_hint(format!("the files were set aside in {}", folder.display()));
        }
        return Err(refuse(session, e, fx));
    }
    if touched.iter().any(|d| d.kind == DriftKind::NotAFile) {
        return Err(refuse(
            session,
            graph_error("graph.write_invalid", "a graph path isn't a regular file"),
            fx,
        ));
    }
    let changes = match session.changes() {
        Ok(c) => c,
        Err(e) => return Err(refuse(session, from_write(e), fx)),
    };
    let base = match writer.snapshot_at(session.base()) {
        Ok(b) => b,
        Err(e) => return Err(refuse(session, from_write(e), fx)),
    };
    let clone = match store.store_id() {
        Ok(c) => c,
        Err(e) => return Err(refuse(session, store_error(e), fx)),
    };
    let journal = match Journal::open(&mode.graph.common) {
        Ok(j) => j,
        Err(e) => return Err(refuse(session, io_error(e), fx)),
    };
    let mut trailers = vec![
        ("Mdkg-Actor".to_owned(), actor.to_owned()),
        ("Mdkg-Clone".to_owned(), clone),
    ];
    trailers.extend(publish.trailers.iter().cloned());
    let req = refwrite::Request {
        id: id.to_owned(),
        base: Some(base),
        changes,
        message: publish.message.clone(),
        trailers,
    };
    let prepared = match writer.prepare(&lock, &req) {
        Ok(p) => p,
        Err(e) => return Err(refuse(session, from_write(e), fx)),
    };
    let intent = Intent {
        prepared: prepared.clone(),
        message: publish.message.clone(),
        actor: actor.to_owned(),
        leases: publish.leases.clone(),
        op: op.to_owned(),
    };
    let unprepare = |e: GraphError| -> GraphError {
        journal.finish(&writer, &lock, &intent).ok();
        e
    };
    if let Err(e) = journal
        .record(&intent)
        .map_err(io_error)
        .and_then(|()| fx.fault("prepared"))
    {
        return Err(refuse(session, unprepare(e), fx));
    }
    if let Err(e) = record(store, &prepared) {
        return Err(refuse(session, unprepare(e), fx));
    }
    // Recorded: from here the store holds the reservation, so a failure
    // leaves the intent for a later replay to publish; status only reports it.
    let pending = |e: GraphError| {
        e.with_hint(format!(
            "the change is recorded; run `{} renew` to publish it (or report it stale); status leaves the intent pending",
            mdkg_format::program::BIN
        ))
    };
    fx.fault("recorded").map_err(pending)?;
    let receipt = writer
        .publish(&lock, &prepared)
        .map_err(from_write)
        .map_err(pending)?;
    fx.fault("published").map_err(pending)?;
    journal
        .finish(&writer, &lock, &intent)
        .map_err(from_write)?;
    let aside = session.finish(&prepared.commit).map_err(from_write)?;
    report_aside(&aside, fx);
    mode.set_commit(&prepared.commit);
    Ok(Wrote::Done(
        value,
        Some(Written {
            prepared: prepared.commit,
            receipt,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mdkg-api-publish-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    /// A command's publishes take its id, then `-2`, `-3`; with none
    /// given one is minted once and suffixed the same way; setting an id
    /// starts the count again.
    #[test]
    fn request_ids_suffix_a_commands_later_publishes() {
        let mut ids = RequestIds::default();
        ids.set(Some("req-1".into()));
        assert_eq!(
            [ids.next_id(), ids.next_id(), ids.next_id()],
            ["req-1", "req-1-2", "req-1-3"]
        );
        assert_eq!(ids.parts(), (Some("req-1".into()), 3));
        let mut minted = RequestIds::default();
        let first = minted.next_id();
        assert!(!first.is_empty());
        assert_eq!(minted.next_id(), format!("{first}-2"));
        minted.set(None);
        assert_eq!(minted.parts(), (None, 0));
        let mut carried = RequestIds::new(Some("req-2".into()), 1);
        assert_eq!(carried.next_id(), "req-2-2");
    }

    #[test]
    fn pending_request_refuses_an_unopenable_journal() {
        let dir = scratch();
        let not_a_directory = dir.join("not-a-directory");
        std::fs::write(&not_a_directory, b"file").expect("file");
        let error = pending_request(&not_a_directory, "request-1")
            .expect_err("a journal that cannot be opened must refuse the request");
        assert!(
            error.diagnostic.code.as_str() == "graph.io"
                || error.diagnostic.message.contains("graph.io"),
            "{error:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stale_intent_hint_names_the_kept_file_and_newer_change() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join(".git")).expect("common folder");
        let journal = Journal::open(&dir.join(".git")).expect("journal");
        let hint = stale_intent_hint(&journal, "request-1");
        assert!(hint.contains(&journal.dir().join("request-1.json").display().to_string()));
        assert!(hint.contains("cannot be published over the newer change"));
        assert!(hint.contains("keep it for recovery and inspect the newer graph change"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
