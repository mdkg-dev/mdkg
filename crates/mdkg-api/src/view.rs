//! Read-only coordinator state for the graph reads (`show`, `list`,
//! `search`, `pack`): who holds a node, its effective status, and the
//! version of it waiting to settle.

use mdkg_coord::{Coordinator, Lease, Scope, Settlement, Status};
use mdkg_coord_sqlite::entries::reads::LedgerReads;
use mdkg_graph::IndexNode;
use schemars::JsonSchema;
use serde::Serialize;

use crate::place::{Place, is_store_scope};
use mdkg_format::time::rfc3339;

/// The lease holding a node, as reads report it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LeaseBrief {
    pub id: String,
    pub owner: String,
    pub scope: String,
    pub until: String,
}

impl LeaseBrief {
    /// Whether the deadline represents a session-held lease with no term.
    pub fn is_session_held_deadline(until: &str) -> bool {
        until == rfc3339(mdkg_coord::lease::HELD_BY_SESSION)
    }
}

/// A version of a node sequenced but not yet on main.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PendingBrief {
    pub changeset: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// Coordinator state for one node.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct CoordinationRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseBrief>,
    /// A version of the node sequenced but not yet on main.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingBrief>,
}

impl CoordinationRecord {
    pub fn is_empty(&self) -> bool {
        self.lease.is_none() && self.pending.is_none()
    }
}

/// A changeset's settlement state, as reads and `status` name it.
pub fn settlement_name(s: Settlement) -> &'static str {
    match s {
        Settlement::Sequenced => "sequenced",
        Settlement::Committed => "committed",
        Settlement::Conflicted => "conflicted",
        Settlement::Abandoned => "abandoned",
    }
}

/// A `role:` or `run:` scope, which never holds or covers a node. A
/// profile C node's `node:` scope is named too, but holds its node.
pub fn is_role_or_turn(scope: &Scope) -> bool {
    let s = scope.as_str();
    s.starts_with("role:") || s.starts_with("run:")
}

/// Read-only coordinator state for `show` and `list`, over one graph's
/// place and one read of its store.
pub struct View {
    place: Place,
    state: Coordinator,
    now: u64,
    /// The ledger's presence and settle records, for settled reads (A29);
    /// none when they can't be read.
    ledger: Option<LedgerReads>,
    /// The leases that may hold a node at `now`, in recorded order
    /// ([`View::node_leases`]).
    node_leases: std::sync::OnceLock<Vec<Lease>>,
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("place", &self.place)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

impl View {
    /// The view of `state` (and the ledger's settle records, when they
    /// could be read) for the graph at `place`, at `now`.
    pub fn new(place: Place, state: Coordinator, ledger: Option<LedgerReads>, now: u64) -> Self {
        Self {
            place,
            state,
            now,
            ledger,
            node_leases: std::sync::OnceLock::new(),
        }
    }

    /// Settled reads (A29, "A done file that didn't settle reads as
    /// unsettled"): a node whose effective status is `done` and that has a
    /// ledger reads `done (unsettled)` unless it settled, so everything
    /// derived from done (dependency readiness, `next`, goal progress)
    /// counts it as not done; `done (unknown)` when that can't be told.
    pub fn mark_unsettled(&self, nodes: &mut [IndexNode]) {
        let done: Vec<usize> = (0..nodes.len())
            .filter(|i| nodes[*i].status.as_deref() == Some("done"))
            .collect();
        if done.is_empty() {
            return;
        }
        let Some(reads) = &self.ledger else {
            for i in done {
                if crate::settled::unknown_without_store(&nodes[i]) {
                    nodes[i].status = Some(crate::settled::UNKNOWN.into());
                }
            }
            return;
        };
        let marks = {
            let refs: Vec<(&IndexNode, Option<String>)> = done
                .iter()
                .map(|i| {
                    let leaf = self.place.scope_for(&nodes[*i].path);
                    let mark = self.state.done_mark(&leaf).map(|c| c.to_string());
                    (&nodes[*i], mark)
                })
                .collect();
            let local = |path: &str| self.place.store_scope(path).is_some();
            let read = |path: &str| self.place.graph_file(path);
            let place = crate::settled::Place {
                read: &read,
                top: &self.place.top,
                prefix: &self.place.prefix,
                store_local: &local,
            };
            crate::settled::unsettled(&place, reads, &refs)
        };
        for (i, mark) in done.into_iter().zip(marks) {
            if let Some(mark) = mark {
                nodes[i].status = Some(mark.into());
            }
        }
    }

    /// The active, unexpired lease covering a node, if any. A role or a
    /// turn never holds a node, even one in a folder named like it.
    /// The node `qid`, when given, is held under its key too: a renamed
    /// copy's lease holds it.
    pub fn holder(&self, graph_path: &str, qid: Option<&str>) -> Option<&Lease> {
        let leaf = self.place.scope_for(graph_path);
        let leases = self.node_leases();
        // A key only matters when a lease holds one for this node's id: a
        // key is `<folder>#<id>`, and an id never holds `#`, so a lease
        // whose key ends in another id can't match below. Working the key
        // out reads the disk, and a listing asks for every node, so it's
        // done only for a node some lease may hold by key.
        let key = qid
            .filter(|q| {
                let id = q.split_once(':').map_or(*q, |(_, id)| id);
                leases.iter().any(|l| {
                    l.node
                        .as_deref()
                        .and_then(|n| n.rsplit_once('#'))
                        .is_some_and(|(_, held)| held.eq_ignore_ascii_case(id))
                })
            })
            .map(|q| self.place.node_key(&leaf, q));
        leases.iter().find(|l| {
            l.scope.contains(&leaf)
                || key
                    .as_deref()
                    .is_some_and(|k| l.node.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(k)))
        })
    }

    /// The confirmed leases active at `now` that may hold a node (no role
    /// or turn), in the order the coordinator recorded them, gathered once
    /// per view: the state keeps every lease it ever recorded, and a
    /// listing asks [`View::holder`] for every node.
    fn node_leases(&self) -> &[Lease] {
        self.node_leases.get_or_init(|| {
            self.state
                .leases()
                .filter(|l| {
                    l.confirmed
                        && l.status == Status::Active
                        && l.deadline > self.now
                        && !is_role_or_turn(&l.scope)
                })
                .cloned()
                .collect()
        })
    }

    /// The effective status: a recorded `review` or `blocked`, else
    /// `done` (a `done` mark whose changeset hasn't been abandoned, or the
    /// file's status), else `progress` while a lease covers the node, else
    /// the file's status. A lease taken to edit a done node's record
    /// doesn't make it in progress again.
    pub fn effective_status(
        &self,
        graph_path: &str,
        qid: Option<&str>,
        file_status: Option<&str>,
    ) -> Option<String> {
        let leaf = self.place.scope_for(graph_path);
        // A profile C node's file is its record: done there is done, over
        // a review or blocked state a crash left before done cleared it.
        if is_store_scope(&leaf) && file_status == Some("done") {
            return Some("done".into());
        }
        if let Some(w) = self.state.work(&leaf) {
            return Some(w.status.clone());
        }
        if self.state.done_mark(&leaf).is_some() || file_status == Some("done") {
            return Some("done".into());
        }
        if self.holder(graph_path, qid).is_some() {
            return Some("progress".into());
        }
        file_status.map(String::from)
    }

    /// The node's lease and pending version, `None` when it has neither.
    pub fn record(&self, graph_path: &str, qid: Option<&str>) -> Option<CoordinationRecord> {
        let leaf = self.place.scope_for(graph_path);
        let lease = self.holder(graph_path, qid).map(|l| LeaseBrief {
            id: l.id.to_string(),
            owner: l.owner.clone(),
            scope: l.scope.to_string(),
            until: rfc3339(l.deadline),
        });
        let pending = self
            .state
            .settlement_queue()
            .into_iter()
            .rev()
            .find(|c| c.changes.contains_key(&leaf))
            .map(|c| PendingBrief {
                changeset: c.id.to_string(),
                state: settlement_name(c.state).into(),
                branch: c.source.as_ref().map(|s| s.branch.clone()),
            });
        let record = CoordinationRecord { lease, pending };
        (!record.is_empty()).then_some(record)
    }
}

/// How [`open_at`] opens a graph's repository and store: the caller's git
/// config files (for the repository check's cache; `None` disables it),
/// its own merge-driver command, the lease TTL and the clock.
#[derive(Debug, Clone, Copy)]
pub struct Opening<'a> {
    pub config_files: Option<&'a [std::path::PathBuf]>,
    pub own_merge_driver: Option<&'a str>,
    pub ttl_ms: u64,
    pub now_ms: u64,
}

/// The one opener of the view: `None` when there's no store to read (not
/// in git, or no coordinator yet), or an error when a store exists or may
/// exist but can't be read, for example one a newer build upgraded.
/// Operations that act on leases must fail on that error, never go on as
/// if nobody held anything (orchestrator, 2026-10-21); reads may warn and
/// go on ([`effective_or_warn`]). The store's upgrade notices and a
/// read-only handle's notice go to `notices`.
pub fn open_at(
    root: &std::path::Path,
    at: Opening<'_>,
    notices: &mut Vec<mdkg_format::Diagnostic>,
) -> Result<Option<View>, mdkg_graph::GraphError> {
    let Some(place) = store_place(root, at)? else {
        return Ok(None);
    };
    let read = crate::store::open_for_read(&place.top, at.ttl_ms)?;
    notices.extend(crate::store::upgrade_notices(&read.store));
    if !read.writable {
        notices.push(crate::store::read_only_notice(
            "store initialization and upgrade writes",
        ));
    }
    view_of(place, &read.store, at.now_ms).map(Some)
}

/// The view of `store` for the graph at `place`.
fn view_of(
    place: Place,
    store: &mdkg_coord_sqlite::Store,
    now_ms: u64,
) -> Result<View, mdkg_graph::GraphError> {
    let state = store.coordinator().map_err(crate::store::store_error)?;
    let ledger = store.ledger_reads().ok();
    Ok(View::new(place, state, ledger, now_ms))
}

/// The place of the graph at `root` when its repository has a store file,
/// `None` when there's none to read, or the error of a store that may be
/// there and can't be reached.
fn store_place(
    root: &std::path::Path,
    at: Opening<'_>,
) -> Result<Option<Place>, mdkg_graph::GraphError> {
    use mdkg_format::Code;
    use mdkg_graph::GraphError;

    use crate::leases::repo::{Repo, store_may_exist};
    use crate::store::{git_error, unreachable_store};

    // Not in git, or in a repository without a store: no coordinator.
    // A store that may be there but git refuses to open (a repository
    // owned by someone else, one it can't read, git missing): an error,
    // never "nobody holds anything".
    let repo = match Repo::open(
        root,
        at.config_files,
        at.own_merge_driver.map(str::to_owned),
    ) {
        Ok(repo) => repo,
        // A skipped `.git` that may hold the store (Repo::open says so).
        Err(e) if e.diagnostic.code == Code::CoordStoreFailed => return Err(e),
        Err(e) => {
            let Some(entry) = store_may_exist(root) else {
                return Ok(None);
            };
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!(
                    "git can't open the repository here ({}), and {} may hold a \
                     coordinator store",
                    e.diagnostic.message,
                    entry.display()
                ),
            )
            .with_hint(
                "check that git is installed and trusts this folder (git config \
                 safe.directory); repair a moved worktree (git worktree repair) or a \
                 `.git` git can't use (HEAD, objects or refs missing, a dangling link); \
                 or check GIT_CEILING_DIRECTORIES, which may hide the repository",
            ));
        }
    };
    let path = mdkg_coord_sqlite::git::store_path(&repo.top).map_err(git_error)?;
    match path.try_exists() {
        Ok(false) => {
            unreachable_store(&path)?;
            return Ok(None);
        }
        Ok(true) => {}
        Err(e) => {
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!("can't read the coordinator store {}: {e}", path.display()),
            )
            .with_hint("check the permissions of the git folder's mdkg/ folder"));
        }
    }
    Ok(Some(repo.place))
}

/// The view for an operation's call, on the graph files it reads (in
/// graph-ref mode, the files its interface bound), with the store opened
/// once, as the graph's options allow (read-only, the upgrade rule), and
/// read-only when this process can't write it. `None` while there's no
/// store, which a read never creates. The store's notices (a read-only
/// handle, an upgrade) go to `notices`. Time is the call's clock
/// ([`crate::Call::now_ms`]).
pub fn open(
    call: &crate::Call,
    notices: &mut Vec<mdkg_format::Diagnostic>,
) -> Result<Option<View>, mdkg_graph::GraphError> {
    let graph = call.graph()?;
    let at = Opening {
        config_files: None,
        own_merge_driver: None,
        ttl_ms: graph.lease_ttl_ms,
        now_ms: call.now_ms(),
    };
    let (place, store) = match graph.mode {
        crate::kernel::Mode::Checkout => {
            let Some(place) = store_place(call.files()?, at)? else {
                return Ok(None);
            };
            let Some(store) = graph.open_store_for_read(notices)? else {
                return Ok(None);
            };
            (place, store)
        }
        crate::kernel::Mode::Ref => {
            let Some(store) = graph.open_store_for_read(notices)? else {
                return Ok(None);
            };
            (ref_place(call)?, store)
        }
    };
    graph
        .guarded(|| view_of(place, &store, at.now_ms))
        .map(Some)
}

/// A graph-ref graph's place, from the call's bound files and its
/// checkout, as `Repo::open` builds it from a command's ref-mode binding:
/// the files are the root, leaf paths are the checkout's, and the graph
/// folders the files' config names are the ref's. Serve and MCP hold no
/// command binding, and git can't run in the files' folder.
pub(crate) fn ref_place(call: &crate::Call) -> Result<Place, mdkg_graph::GraphError> {
    if let Some(tip) = call.tip() {
        return Place::at_tip(call.top().to_path_buf(), std::sync::Arc::clone(tip));
    }
    let files = call.files()?;
    let config = mdkg_graph::config::load(files)?;
    let paths =
        mdkg_graph::graphref::graph_paths(&config).map_err(crate::leases::graph::from_ref)?;
    Ok(Place::new(
        files.to_path_buf(),
        call.top().to_path_buf(),
        String::new(),
        Some(std::sync::Arc::new(crate::place::RefPaths {
            root: files.to_path_buf(),
            paths,
        })),
    ))
}

/// For reads: sets each node's effective status from the opened view, and
/// returns the view for later lookups. A store that exists and can't be
/// read (one a newer build upgraded, a damaged file, git refusing the
/// repository) gives a `coord.store_failed` warning that the coordinator
/// was skipped, instead of silently showing no leases (orchestrator,
/// 2026-10-21).
pub fn effective_or_warn(
    opened: Result<Option<View>, mdkg_graph::GraphError>,
    nodes: &mut [IndexNode],
) -> (Option<View>, Vec<mdkg_format::Diagnostic>) {
    match opened {
        Ok(view) => {
            if let Some(v) = &view {
                crate::records::set_effective(v, nodes);
            }
            (view, Vec::new())
        }
        Err(e) => {
            // Only the store can say a done node settled (A29).
            crate::records::mark_unknown(nodes);
            let mut d = *e.diagnostic;
            d.severity = mdkg_format::Severity::Warning;
            // A read-only read skipped a store it couldn't read without
            // writing: the skipped write is the read-only switch's
            // (RULINGS1118); the message keeps the reason.
            if matches!(
                d.code,
                mdkg_format::Code::StoreReadWouldCreate | mdkg_format::Code::StoreReadIdleWal
            ) {
                d.code = mdkg_format::Code::StoreReadOnly;
            }
            d.message = format!(
                "the coordinator was skipped, so leases and states aren't shown: {}",
                d.message
            );
            (None, vec![d])
        }
    }
}

/// For operations that act on leases (hand out work, write files): a
/// store that exists and can't be read fails the operation, so it never
/// goes on as if nobody held anything.
pub fn effective_or_fail(
    opened: Result<Option<View>, mdkg_graph::GraphError>,
    nodes: &mut [IndexNode],
) -> Result<Option<View>, mdkg_graph::GraphError> {
    let view = opened?;
    if let Some(v) = &view {
        crate::records::set_effective(v, nodes);
    }
    Ok(view)
}
