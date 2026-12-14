//! The graph and repository behind entry ops: the ledger's [`Env`] over
//! the graph ref, the common directory and the store, and node handles.

use std::path::{Path, PathBuf};

use mdkg_coord::Scope;
use mdkg_coord_sqlite::entries::op::is_full_id;
use mdkg_coord_sqlite::entries::{self, AgentFacts, Class, EntryError, Env, NodeFolder};
use mdkg_coord_sqlite::{Store, git, ledger::NodeLink};
use mdkg_format::Code;
use mdkg_graph::{GraphError, IndexNode};
use serde_json::Value;

use crate::agents::definition::{Definition, LauncherRead};
use crate::entries::NO_GRAPH;
use crate::git_env::{GitEnv, git_error, git_read, graph_commit, unclassed};
use crate::graph_ref::{blob, blob_capped, graph_ref_config, json_of, tree_item};
use crate::leases::repo::Repo;

/// What an entry op's caller supplies that the kernel doesn't read for
/// itself: its clock, the turn its process runs in, and how it opens the
/// coordinator store.
pub struct Inputs<'a> {
    /// The caller's clock, in milliseconds since the Unix epoch.
    pub now: u64,
    /// The process carries a live turn mark (`MDKG_RUN_TURN`).
    pub turn_marked: bool,
    /// The actor the process names (`MDKG_ACTOR`), if any.
    pub actor_named: Option<String>,
    /// Opens the coordinator store, as the caller opens it.
    pub open_store: &'a dyn Fn() -> Result<Store, GraphError>,
    /// The caller's debug-only write fault (`MDKG_FAIL_AFTER` at the
    /// CLI's edge), which `done`'s settle reads
    /// ([`crate::entries::settling::Settling`]). Release builds ignore it.
    pub fail_after: Option<String>,
    /// The host's launcher read of a committed definition
    /// ([`crate::Options::launcher_read`]), which the class read runs on
    /// every committed agent: `None` checks only the kernel's records.
    pub launcher_read: Option<LauncherRead>,
}

impl std::fmt::Debug for Inputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inputs")
            .field("turn_marked", &self.turn_marked)
            .field("actor_named", &self.actor_named)
            .finish_non_exhaustive()
    }
}

/// The graph and repository behind entry ops.
pub struct RepoEnv<'a> {
    repo: &'a Repo,
    inputs: &'a Inputs<'a>,
    /// The git half: commits, trees and blobs in the common directory.
    pub(super) git: GitEnv,
    pub(super) store: Option<&'a Store>,
    /// The launcher's folder (`<common>/mdkg/run`): saved specs and turn
    /// records.
    run_dir: PathBuf,
    /// The graph's id, which turn records are keyed on, or why it can't be
    /// read: a running turn can't be ruled out then.
    graph: Result<uuid::Uuid, String>,
    /// The graph lock, shared, held from before the op's store write
    /// transaction until this is dropped after it commits; none for an env
    /// that reads only commits and trees ([`RepoEnv::git_only`]), which
    /// then reads no class and no node folder.
    lock: Option<GraphReadLock>,
    /// A preview can read classes at one immutable tip without taking a write-side lock.
    preview: bool,
    /// The graph commit this env's class and folder reads use, pinned on
    /// first use for its life ([`graph_commit`]), or why there's none.
    tip: std::cell::OnceCell<Result<String, String>>,
    /// The notes resolving a handle gave, for the caller to show
    /// ([`RepoEnv::take_notes`]).
    notes: std::cell::RefCell<Vec<mdkg_format::Diagnostic>>,
    /// The graph authority's config and index at [`RepoEnv::graph_tip`],
    /// read once, when a head-checked op or the gate first needs it
    /// ([`RepoEnv::resolve_on_graph`]).
    authority: std::cell::OnceCell<Result<Authority, GraphError>>,
    /// Keep checkout verdicts on the same body that resolved their target.
    checkout: std::cell::OnceCell<Result<mdkg_graph::Index, GraphError>>,
    terms: std::cell::RefCell<std::collections::HashMap<String, Vec<entries::RequirementKey>>>,
    /// The op the ledger judges checks the reviewer's head
    /// ([`Env::head_checked`]): its node handles and folders are read on
    /// the graph authority.
    head_checked: std::cell::Cell<bool>,
}

/// The graph authority as read: its config, its index, and the graph
/// commit it was read at, or `None` where this checkout's own files are
/// the authority (ref mode, or no graph ref and no graph checkout).
type Authority = (mdkg_graph::Config, mdkg_graph::Index, Option<String>);

/// The graph lock, shared, for reading agent classes from the graph ref when
/// an op is judged: the OS lock the graph ref's writers hold exclusive while
/// they publish (`<common>/mdkg/graph/lock`,
/// `mdkg_graph::refwrite::GraphLock`), taken before the op's store write
/// transaction and held until it commits (the graph lock first, then the
/// store). So no definition can be published between the class read and the
/// op's commit. It is the graph crate's own lock,
/// `GraphLock::shared(common, LockMode::Local)`: its file checks, and its
/// refusal of a lock on a network filesystem, are that crate's.
pub struct GraphReadLock {
    _graph: mdkg_graph::refwrite::GraphLock,
    /// `<common>/mdkg/graph-worktree.lock`, shared, which today's graph
    /// writers (`agents edit` and the graph checkout's writes) hold
    /// exclusive: taken after the graph lock, in that fixed order, until
    /// those writers move to the graph lock. None inside this thread's own
    /// guarded graph write, whose exclusive lock covers the read.
    _writers: Option<std::fs::File>,
}

impl std::fmt::Debug for GraphReadLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphReadLock").finish_non_exhaustive()
    }
}

/// How long an entry read waits for the graph writers' lock.
const WRITERS_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

impl GraphReadLock {
    pub fn shared(common: &Path) -> Result<Self, GraphError> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let fail = |e: std::io::Error| {
            GraphError::failure(Code::EntryGit, format!("can't take the graph lock: {e}"))
        };
        // Held for the env's whole life: nothing holding a `RepoEnv` may take
        // the exclusive graph lock in this process, which would wait on this
        // one (a second open can't upgrade it). It also makes
        // `<common>/mdkg`, private, for the writers' lock below.
        let graph =
            mdkg_graph::refwrite::GraphLock::shared(common, mdkg_graph::refwrite::LockMode::Local)
                .map_err(|e| fail(std::io::Error::other(e.to_string())))?;
        let writers = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(common.join("mdkg").join("graph-worktree.lock"))
            .map_err(fail)?;
        let meta = writers.metadata().map_err(fail)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(fail(std::io::Error::other(
                "the graph writers' lock must be a regular file with one link",
            )));
        }
        // A command run in the graph checkout holds the writers' lock
        // exclusive for its whole dispatch. flock locks on two open files
        // conflict even in one process, so locking it again here would
        // wait on that guard until the timeout: the guard covers the read.
        if mdkg_session::install::worktree::holds_graph_writer(&meta) {
            return Ok(Self {
                _graph: graph,
                _writers: None,
            });
        }
        // Bounded like the writers' own wait on it (60 s, polled every 50
        // ms), so a stuck writer refuses with a hint instead of hanging.
        let started = std::time::Instant::now();
        loop {
            let acquired = writers.try_lock_shared();
            match acquired {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => (),
                Err(std::fs::TryLockError::Error(e)) => return Err(fail(e)),
            }
            if started.elapsed() >= WRITERS_WAIT {
                return Err(GraphError::failure(
                    Code::EntryGit,
                    format!(
                        "graph checkout busy: timed out waiting for {}",
                        common.join("mdkg/graph-worktree.lock").display()
                    ),
                )
                .with_hint(
                    "Let the active graph writer finish, then retry. Do not remove the lock file.",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Ok(Self {
            _graph: graph,
            _writers: Some(writers),
        })
    }
}

impl std::fmt::Debug for RepoEnv<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoEnv")
            .field("common", &self.git.common())
            .finish_non_exhaustive()
    }
}

impl<'a> RepoEnv<'a> {
    pub fn new(repo: &'a Repo, inputs: &'a Inputs<'a>) -> Result<Self, GraphError> {
        Self::open(repo, inputs, false)
    }

    /// A read-only prediction. It pins committed definitions at one tip
    /// and creates no lock files. The writer still takes the graph lock.
    pub(crate) fn preview(repo: &'a Repo, inputs: &'a Inputs<'a>) -> Result<Self, GraphError> {
        Self::open(repo, inputs, true)
    }

    fn open(repo: &'a Repo, inputs: &'a Inputs<'a>, preview: bool) -> Result<Self, GraphError> {
        let git = GitEnv::new(&repo.top)?;
        let run_dir = git.common().join("mdkg").join("run");
        // Before any store transaction this env takes part in.
        let lock = if preview {
            None
        } else {
            Some(GraphReadLock::shared(git.common())?)
        };
        let config = mdkg_graph::config::load(&repo.root)
            .map_err(|e| format!("its config can't be read: {e}"));
        let graph = config.and_then(|c| {
            c.graph_id
                .ok_or_else(|| "the graph has no graph_id".to_string())
                .and_then(|id| {
                    uuid::Uuid::parse_str(&id.to_string()).map_err(|e| format!("graph_id: {e}"))
                })
        });
        Ok(Self {
            repo,
            inputs,
            git,
            store: None,
            run_dir,
            graph,
            lock,
            preview,
            tip: std::cell::OnceCell::new(),
            notes: std::cell::RefCell::default(),
            authority: std::cell::OnceCell::new(),
            checkout: std::cell::OnceCell::new(),
            terms: Default::default(),
            head_checked: std::cell::Cell::new(false),
        })
    }

    /// An env for the gate alone, which reads only commits, trees and
    /// blobs in the common directory, never the graph ref's classes or
    /// node folders: it takes no graph lock, so `done` run by a graph
    /// writer that holds the writers' lock never waits on itself. Its
    /// class and folder reads refuse. Its node lookup
    /// ([`RepoEnv::resolve_graph_first`]) reads the graph authority's
    /// committed objects at one tip, which no ref publish changes.
    pub fn git_only(repo: &'a Repo, inputs: &'a Inputs<'a>) -> Result<Self, GraphError> {
        let git = GitEnv::new(&repo.top)?;
        Ok(Self {
            repo,
            inputs,
            run_dir: git.common().join("mdkg").join("run"),
            git,
            store: None,
            graph: Err("the gate's env reads no graph".into()),
            lock: None,
            preview: false,
            tip: std::cell::OnceCell::new(),
            notes: std::cell::RefCell::default(),
            authority: std::cell::OnceCell::new(),
            checkout: std::cell::OnceCell::new(),
            terms: Default::default(),
            head_checked: std::cell::Cell::new(false),
        })
    }

    /// The store this env's ledger reads go through, opened by the caller
    /// before the op's write transaction.
    pub fn set_store(&mut self, store: &'a Store) {
        self.store = Some(store);
    }

    /// The node a handle names in this checkout's graph, with the notes
    /// naming it when the handle isn't its full id, for the caller to
    /// show: every op's lookup but a head-checked one's.
    pub fn resolve(
        &self,
        handle: &str,
    ) -> Result<(IndexNode, Vec<mdkg_format::Diagnostic>), GraphError> {
        let index = self
            .checkout
            .get_or_init(|| checkout_index(self.repo))
            .as_ref()
            .map_err(Clone::clone)?;
        noted_node(index, handle, "id").map(|(n, notes)| (n.clone(), notes))
    }

    /// [`RepoEnv::resolve`] on the graph authority, at the commit this env
    /// pins for its class and folder reads, never on this checkout's tree or
    /// config: a head-checked op's lookup ([`Action::checks_head`]), which is
    /// given from the candidate's checkout, whose tree may predate the node.
    /// In ref mode this repository's files are the graph ref's; with no graph
    /// ref or registered graph checkout, this checkout's own graph is the
    /// authority.
    ///
    /// [`Action::checks_head`]: mdkg_coord_sqlite::entries::op::Action::checks_head
    pub fn resolve_on_graph(
        &self,
        handle: &str,
    ) -> Result<(IndexNode, Vec<mdkg_format::Diagnostic>), GraphError> {
        let (_, index, _) = self.authority()?;
        noted_node(index, handle, "id").map(|(n, notes)| (n.clone(), notes))
    }

    /// The gate's node: on the graph authority
    /// ([`RepoEnv::resolve_on_graph`]), so a node filed on the room's graph
    /// is found before any `graph sync-checkout`, and in this checkout
    /// ([`RepoEnv::resolve`]) only where the graph has no node the handle
    /// names. It reads the two and moves neither. A node both hold is the
    /// graph's copy, with a `node.graph_copy` warning when this checkout's
    /// copy differs in what the gate judges (its id or requirements). A
    /// handle neither names is `node.not_found`, naming both places looked
    /// in; any other refusal on the graph (an ambiguous handle, an unreadable
    /// authority) is the answer, with no fallback.
    ///
    /// Where the authority is the one place there is, the miss names it:
    /// in ref mode the graph ref, whose cache this repository's files are
    /// (a code checkout holds no graph to fall back to: `graph.checkout_read`),
    /// and with no graph ref or graph checkout recorded, this checkout.
    ///
    /// It reads committed objects and files only, so the gate's
    /// [`RepoEnv::git_only`] env, which takes no graph lock, serves it.
    pub fn resolve_graph_first(
        &self,
        handle: &str,
    ) -> Result<(IndexNode, Vec<mdkg_format::Diagnostic>), GraphError> {
        let found = self.resolve_on_graph(handle);
        let (_, _, at) = self.authority()?;
        let Some(at) = at else {
            let place = match &self.repo.mode {
                Some(m) => format!("on the room's graph ref {}", m.graph.name),
                None => "in this checkout, which holds the room's graph (no graph ref or \
                         graph checkout is recorded)"
                    .to_string(),
            };
            return found.map_err(|e| not_in(e, handle, &place));
        };
        let places = format!("on the room's graph at {at} or in this checkout");
        match found {
            Ok((node, mut notes)) => {
                // This checkout's copy of the same node (its UUID, under
                // any type) agrees when it agrees on what the gate judges
                // of the node: its id, and its requirements (each one's id,
                // statement, relations, verify clause and retirement; not
                // the line it's on).
                let uuid = |n: &IndexNode| NodeLink::of(&n.id).ok().map(|l| l.uuid);
                if let Ok((here, _)) = self.resolve(&node.id)
                    && (here.id == node.id || uuid(&here).is_some() && uuid(&here) == uuid(&node))
                    && (here.id != node.id || judged(&here.body) != judged(&node.body))
                {
                    let named = if here.id == node.id {
                        String::new()
                    } else {
                        format!(" (as {})", here.id)
                    };
                    notes.push(
                        mdkg_format::Diagnostic::warning(
                            Code::NodeGraphCopy,
                            format!(
                                "{}{named} differs in this checkout from the room's graph at \
                                 {at} in its id or requirements: the gate judged the graph's copy",
                                node.id
                            ),
                        )
                        .with_hint(
                            "the graph's copy is the one the gate judges; bring this checkout \
                             up to the graph to read the same node here",
                        ),
                    );
                }
                Ok((node, notes))
            }
            Err(e) if e.code() == Code::NodeNotFound => {
                self.resolve(handle).map_err(|e| not_in(e, handle, &places))
            }
            Err(e) => Err(e),
        }
    }

    /// A head-checked op's node ([`Action::checks_head`]), named only by its
    /// full canonical id ([`is_full_id`]), checked before anything is read,
    /// and read on the graph authority ([`RepoEnv::resolve_on_graph`]), where
    /// it must be that node's id exactly (a stale type is refused too). No
    /// other handle is resolved for such an op, in any mode, so a title the
    /// graph gave another node never carries a verdict to it.
    ///
    /// [`Action::checks_head`]: mdkg_coord_sqlite::entries::op::Action::checks_head
    pub fn resolve_head_checked(
        &self,
        handle: &str,
    ) -> Result<(IndexNode, Vec<mdkg_format::Diagnostic>), GraphError> {
        let short = || crate::entries::entry_failure(EntryError::ShortHandle("node".into()));
        if !is_full_id(handle) {
            return Err(short());
        }
        let (node, notes) = self.resolve_on_graph(handle)?;
        if node.id != handle {
            return Err(short());
        }
        Ok((node, notes))
    }

    /// The graph authority's config and index, and the graph commit they
    /// were read at ([`RepoEnv::resolve_on_graph`]).
    fn authority(&self) -> Result<&Authority, GraphError> {
        self.authority
            .get_or_init(|| self.read_authority())
            .as_ref()
            .map_err(Clone::clone)
    }

    fn read_authority(&self) -> Result<Authority, GraphError> {
        let worktree = || {
            let config = mdkg_graph::config::load(&self.repo.root)?;
            let index = mdkg_graph::index::build(&self.repo.root, &config)?;
            Ok((config, index, None))
        };
        if self.repo.mode.is_some() {
            return worktree();
        }
        let tip = match self.graph_tip() {
            Ok(tip) => tip,
            Err(EntryError::Unclassed(why)) if why == NO_GRAPH => return worktree(),
            Err(EntryError::Unclassed(why)) => {
                return Err(GraphError::failure(Code::GraphAuthorityInvalid, why));
            }
            Err(e) => return Err(crate::entries::entry_failure(e)),
        };
        committed_authority(self.repo, tip)
    }

    /// Whether the graph authority holds `node` as machine-local work: a
    /// file in the store's work folder that the authority's own config
    /// names, never the one this checkout's config would.
    fn local_on_graph(&self, node: &NodeLink) -> Result<bool, EntryError> {
        let (config, index, _) = self
            .authority()
            .map_err(|e| unclassed(e.diagnostic.message))?;
        let Some(dir) = &config.store_work_dir else {
            return Ok(false);
        };
        Ok(noted_node(index, &node.id, "id").is_ok_and(|(found, _)| {
            mdkg_graph::store_work::is_store_path(&found.path)
                && self.repo.root.join(&found.path).starts_with(dir)
        }))
    }

    /// Pin each node's terms and report graph-copy warnings once, even
    /// for a batch or a residual naming several requirements.
    pub(super) fn prepare_terms(&self, node: &NodeLink) -> Result<(), GraphError> {
        if !self.terms.borrow().contains_key(&node.id) {
            let (current, notes) = self.resolve_graph_first(&node.id)?;
            self.notes.borrow_mut().extend(notes);
            self.terms.borrow_mut().insert(
                node.id.clone(),
                super::gate::requirement_keys(&current.body),
            );
        }
        Ok(())
    }

    /// The notes resolving node handles gave so far, which the caller
    /// shows.
    pub fn take_notes(&self) -> Vec<mdkg_format::Diagnostic> {
        std::mem::take(&mut self.notes.borrow_mut())
    }

    /// The graph commit [`graph_commit`] pins, read once: the graph lock
    /// this env holds keeps a ref publish from moving it meanwhile. With
    /// none, classes and node folders refuse ([`NO_GRAPH`]).
    fn graph_tip(&self) -> Result<String, EntryError> {
        self.tip
            .get_or_init(|| {
                graph_commit(&self.repo.top, &self.repo.prefix)?.ok_or_else(|| NO_GRAPH.to_string())
            })
            .clone()
            .map_err(unclassed)
    }

    fn held(&self) -> Result<&GraphReadLock, EntryError> {
        self.lock
            .as_ref()
            .ok_or_else(|| unclassed("the gate's env reads no classes or node folders"))
    }
}

impl Env for RepoEnv<'_> {
    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        let found = if self.head_checked.get() {
            self.resolve_head_checked(handle)
        } else {
            self.resolve(handle)
        };
        let (node, notes) = found.map_err(|e| {
            if e.code() == Code::NodeNotFound {
                EntryError::NodeNotFound(handle.into())
            } else {
                EntryError::Graph(e.code(), e.diagnostic.message)
            }
        })?;
        self.notes.borrow_mut().extend(notes);
        NodeLink::of(&node.id).map_err(|_| EntryError::NodeNotFound(handle.into()))
    }

    fn requirement_digest(
        &self,
        node: &NodeLink,
        requirement: &str,
    ) -> Result<Option<String>, EntryError> {
        self.prepare_terms(node)
            .map_err(|e| EntryError::Graph(e.code(), e.diagnostic.message))?;
        Ok(self.terms.borrow()[&node.id]
            .iter()
            .find(|r| r.id == requirement)
            .map(|r| r.digest.clone()))
    }

    fn trailers(
        &self,
        base: &str,
        head: &str,
    ) -> Result<mdkg_coord_sqlite::ledger::Trailers, EntryError> {
        self.git.trailers(base, head)
    }

    fn holds(&self, actor: &str, role: &str) -> bool {
        let Some(store) = self.store else {
            return false;
        };
        let now = self.inputs.now;
        store.coordinator().is_ok_and(|state| {
            state
                .holders(&Scope::new(role))
                .any(|l| l.owner == actor && l.deadline > now)
        })
    }

    /// Read from the graph ref's objects each time it's called, which the
    /// store does inside the op's write transaction. A person needs no
    /// agent definitions.
    fn definitions(&self, actor: &str) -> Result<Option<(Class, Vec<String>)>, EntryError> {
        if crate::actor::is_person(actor) {
            return Ok(Some((Class::Person, Vec::new())));
        }
        let tip = self.graph_tip()?;
        let common = self.git.common();
        let prefix = &self.repo.prefix;
        let launcher = self.inputs.launcher_read;
        let agents = if self.preview {
            agent_facts(common, prefix, &tip, launcher)
        } else {
            committed_agents(self.held()?, common, prefix, &tip, launcher)
        }?;
        let subordinates = Class::subordinates(actor, &agents);
        let relied: Vec<&str> = std::iter::once(actor)
            .chain(subordinates.iter().map(String::as_str))
            .collect();
        let mismatched = spec_mismatches(&self.run_dir, &agents, &relied)?;
        if !mismatched.is_empty() {
            return Err(unclassed(format!(
                "an agent this actor's class relies on runs with another role or reports_to                  than the graph ref commits ({})",
                mismatched.join(", ")
            )));
        }
        Ok(Some((Class::of(actor, &agents), subordinates)))
    }

    /// A process with a live turn mark is in a turn whatever actor it names
    /// (`--as` or `MDKG_ACTOR`): a turn can't act as its coordinator through
    /// the CLI or MCP.
    fn in_turn(&self, actor: &str) -> Result<bool, EntryError> {
        if self.inputs.turn_marked {
            return Ok(true);
        }
        let named = if crate::actor::has_person_prefix(actor) {
            match self.inputs.actor_named.clone() {
                Some(a) => a,
                None => return Ok(false),
            }
        } else {
            actor.to_string()
        };
        let graph = self.graph.as_ref().map_err(|why| {
            unclassed(format!(
                "the graph's id can't be read ({why}), so a running turn can't be ruled out"
            ))
        })?;
        turn_running(&self.run_dir, *graph, &named)
    }

    /// From the graph ref, never the invoking checkout: the folder of the one
    /// node file the graph ref's tip holds with this id, among the node
    /// folders its committed config names. A local node (in the store's work
    /// folder, which no git ref holds) is keyed in this graph's own folder,
    /// as [`Repo::node_key`] keys it; any other node the tip doesn't hold has
    /// no lease on it, so no worker and no coordinator.
    fn node_folder(&self, node: &NodeLink) -> Result<NodeFolder, EntryError> {
        let tip = self.graph_tip()?;
        if let Some(folder) = graph_ref_folder(
            self.held()?,
            self.git.common(),
            &self.repo.prefix,
            &tip,
            node,
        )? {
            return Ok(NodeFolder::In(folder));
        }
        // A head-checked op's node is the authority's, local work by the
        // authority's config; any other op's, this checkout's.
        let local = if self.head_checked.get() {
            self.local_on_graph(node)?
        } else {
            self.resolve(&node.id)
                .ok()
                .is_some_and(|(found, _)| self.repo.store_scope(&found.path).is_some())
        };
        Ok(if local {
            NodeFolder::In(self.repo.graph_scope().as_str().to_lowercase())
        } else {
            NodeFolder::Nowhere
        })
    }

    /// From the committed config, as the send that opens a round reads it
    /// ([`crate::mail::routing_mailboxes`]): a repair names a recipient
    /// the graph designates now.
    fn routing_mailboxes(&self) -> Result<Vec<String>, EntryError> {
        let config = self
            .repo
            .committed_config()
            .map_err(|e| unclassed(e.diagnostic.message))?;
        crate::mail::routing_mailboxes(&config).map_err(|e| unclassed(e.diagnostic.message))
    }

    /// From the committed config, as the send that opens a round reads it
    /// ([`crate::mail::round_cap`]).
    fn round_cap(&self) -> Result<usize, EntryError> {
        let config = self
            .repo
            .committed_config()
            .map_err(|e| unclassed(e.diagnostic.message))?;
        crate::mail::round_cap(&config).map_err(|e| unclassed(e.diagnostic.message))
    }

    /// From the committed config, as the gate reads it
    /// ([`crate::entries::gate::blocking_severity`]).
    fn blocking_severity(&self) -> Result<&'static str, EntryError> {
        let config = self
            .repo
            .committed_config()
            .map_err(|e| unclassed(e.diagnostic.message))?;
        crate::entries::gate::blocking_severity(&config)
            .map_err(|e| unclassed(e.diagnostic.message))
    }

    // The git half reads through the kernel's GitEnv. This forwarding
    // goes when the graph half above (node, holds, definitions, in_turn,
    // node_folder) moves into mdkg-api with the entries operations.

    fn commit(&self, sha: &str) -> Result<String, EntryError> {
        self.git.commit(sha)
    }

    /// The invoking checkout's HEAD (`repo.top`: in ref mode too, the
    /// caller's own checkout, never the graph's).
    fn checkout_head(&self) -> Result<String, EntryError> {
        mdkg_git::commit_of(&self.repo.top, "HEAD").map_err(git_error)
    }

    fn head_checked(&self, yes: bool) {
        self.head_checked.set(yes);
    }

    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        self.git.contains(ancestor, head)
    }

    fn contains_in_process(&self, ancestor: &str, head: &str) -> Result<Option<bool>, EntryError> {
        self.git.contains_in_process(ancestor, head)
    }

    fn latest_heads(&self, heads: &[String], at: &str) -> Result<Vec<String>, EntryError> {
        self.git.latest_heads(heads, at)
    }

    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        self.git.main_tips()
    }

    fn clean_remerge(&self, merge: &str, paths: &[String]) -> Result<bool, EntryError> {
        self.git.clean_remerge(merge, paths)
    }

    fn main_reflog(&self) -> Result<Option<entries::ReflogMoves>, EntryError> {
        self.git.main_reflog()
    }

    fn on_first_parent_line(&self, c: &str, at: &str) -> Result<bool, EntryError> {
        self.git.on_first_parent_line(c, at)
    }

    fn entry_merge(
        &self,
        f: &str,
        at: &str,
    ) -> Result<Option<(String, String, String)>, EntryError> {
        self.git.entry_merge(f, at)
    }

    fn range_commits(
        &self,
        base: &str,
        head: &str,
        first_parent: bool,
    ) -> Result<Option<entries::RangeCommits>, EntryError> {
        self.git.range_commits(base, head, first_parent)
    }

    fn verification_range(
        &self,
        base: &str,
        head: &str,
    ) -> Result<Option<entries::RangeCommits>, EntryError> {
        self.git.verification_range(base, head)
    }

    fn verification_contains(
        &self,
        ancestor: &str,
        head: &str,
    ) -> Result<Option<bool>, EntryError> {
        self.git.verification_contains(ancestor, head)
    }

    fn verification_paths(
        &self,
        parent: Option<&str>,
        commit: &str,
    ) -> Result<Option<std::collections::BTreeSet<String>>, EntryError> {
        self.git.verification_paths(parent, commit)
    }

    fn verification_remerge(
        &self,
        commit: &str,
        paths: &[String],
    ) -> Result<Option<bool>, EntryError> {
        self.git.verification_remerge(commit, paths)
    }

    fn diff_paths(
        &self,
        a: &str,
        b: &str,
    ) -> Result<std::collections::BTreeSet<String>, EntryError> {
        self.git.diff_paths(a, b)
    }

    /// The graph root's `.mdkg` folder from the worktree's top.
    fn graph_root(&self) -> Option<String> {
        Some(format!("{}.mdkg/", self.repo.prefix))
    }

    fn commit_paths(
        &self,
        c: &str,
    ) -> Result<(std::collections::BTreeSet<String>, Option<String>), EntryError> {
        self.git.commit_paths(c)
    }

    fn tree_entry(&self, at: &str, path: &str) -> Result<Option<String>, EntryError> {
        self.git.tree_entry(at, path)
    }

    fn commit_tree(&self, c: &str) -> Result<String, EntryError> {
        self.git.commit_tree(c)
    }

    fn blob(&self, oid: &str) -> Result<Vec<u8>, EntryError> {
        self.git.blob(oid)
    }
}

/// The node folder (lowercase, as lease keys spell it) of the one node the
/// graph ref's tip holds with `node`'s UUID, among the graph's document
/// folders as the indexer discovers them: `core`, `design` and `work` under
/// each workspace folder its committed config enables (`<prefix>.mdkg` alone
/// without one). A candidate is a node only by the indexer's own rules: its
/// file rule (`discovery::is_node_document`: a `.md` file, never a core page
/// or one past the depth limit) and its parser with the graph's options
/// (`index::parse_options`), with an id naming that UUID (a retype keeps it);
/// a match anywhere else, templates, fixtures, skills or an archive under
/// `.mdkg` included, is never a node and confers nothing. The folder returned
/// is the lease-key rule's ([`crate::place::innermost_node_folder`]), the one
/// lease creation keys the file in. A file over the graph's size limit is
/// skipped, as the indexer refuses it. `None` when the tip holds no such
/// node, or no format 0.7 config; two, or any git failure, refuse.
fn graph_ref_folder(
    _held: &GraphReadLock,
    common: &Path,
    prefix: &str,
    tip: &str,
    node: &NodeLink,
) -> Result<Option<String>, EntryError> {
    let uuid = node.uuid.to_ascii_lowercase();
    if uuid.is_empty() || !uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(unclassed(format!(
            "{:?} isn't a node UUID the graph ref can be searched for",
            node.uuid
        )));
    }
    let own = format!("{prefix}.mdkg");
    // A graph ref without a config holds no graph, and a graph in an
    // older format parses with templates read from a checkout: neither
    // names a node here (fail closed).
    let Some(config) = graph_ref_config(common, tip, prefix)? else {
        return Ok(None);
    };
    // Format 0.7's templates are its node schema, read from no folder.
    let schemas = mdkg_graph::templates::load(Path::new(""), &config)
        .map_err(|_| unclassed("can't load the node schema"))?
        .schemas;
    let opts = mdkg_graph::index::parse_options(&config, &schemas);
    let cap = usize::try_from(config.limits.max_file_bytes).unwrap_or(usize::MAX);
    // The enabled workspaces' folders discover the node, as the indexer does;
    // its lease folder is then the lease-key rule's over every workspace's
    // folder.
    let folders: Vec<String> = config
        .workspaces
        .iter()
        .filter(|w| w.enabled)
        .map(|w| format!("{prefix}{}", crate::place::workspace_folder(w)))
        .collect();
    if folders.is_empty() {
        return Ok(None);
    }
    let lease_folders: Vec<Scope> = std::iter::once(own.clone())
        .chain(
            config
                .workspaces
                .iter()
                .map(|w| format!("{prefix}{}", crate::place::workspace_folder(w))),
        )
        .map(Scope::new)
        .collect();
    // The node grammar allows space around the key; the value is the
    // typed id, which a retype changes but whose UUID it keeps.
    let pattern = format!("^[[:space:]]*id[[:space:]]*:.*{uuid}");
    let mut grep = git::common_command(common).args([
        "--literal-pathspecs",
        "grep",
        "-l",
        "-z",
        "-I",
        "-i",
        "-E",
        "-e",
        &pattern,
        tip,
        "--",
    ]);
    for f in &folders {
        for docs in mdkg_graph::discovery::DOC_FOLDERS {
            grep = grep.arg(format!("{f}/{docs}"));
        }
    }
    let out = grep.run(None).map_err(git_error)?;
    let listed = match out.status.code() {
        Some(0) => out.stdout,
        Some(1) => return Ok(None),
        _ => return Err(unclassed("can't search the graph ref for the node's file")),
    };
    let lead = format!("{tip}:");
    let mut found: Vec<(String, String)> = Vec::new();
    for hit in listed.split(|b| *b == 0).filter(|h| !h.is_empty()) {
        let hit = String::from_utf8(hit.to_vec())
            .map_err(|_| unclassed("a node file's path on the graph ref isn't UTF-8"))?;
        let path = hit
            .strip_prefix(&lead)
            .ok_or_else(|| unclassed("can't read the graph ref's search results"))?;
        // The indexer's own file rule, under a folder whose document it is:
        // never a `.MD` file, a core page or one past the depth limit.
        let discovered = folders.iter().any(|f| {
            path.strip_prefix(f.as_str())
                .and_then(|r| r.strip_prefix('/'))
                .is_some_and(|rel| {
                    mdkg_graph::discovery::is_node_document(rel, config.limits.max_depth)
                })
        });
        if !discovered {
            continue;
        }
        // Its folder by the lease-key rule, the innermost node folder holding
        // the file, never the one that discovered it: with workspaces nested
        // in each other's folders the two differ, and the gate would read
        // another lease as the node's.
        let Some(folder) = crate::place::innermost_node_folder(&lease_folders, &Scope::new(path))
        else {
            continue;
        };
        let Some((mode, _, oid)) = tree_item(common, tip, path)? else {
            continue;
        };
        if mode != "100644" && mode != "100755" {
            continue;
        }
        let size = git_read(common, &["cat-file", "-s", &oid])?
            .and_then(|o| String::from_utf8_lossy(&o).trim().parse::<usize>().ok())
            .ok_or_else(|| unclassed(format!("can't read {path}'s size on the graph ref")))?;
        if size > cap {
            continue;
        }
        let bytes = blob_capped(common, &oid, path, cap)?;
        // The indexer's own node rules: a document it would refuse, or one
        // bearing a v2 identity, is never a node.
        let text = String::from_utf8_lossy(&bytes);
        let named = mdkg_format::node::parse_node(&text, path, &opts)
            .ok()
            .filter(|n| n.identity.is_none())
            .and_then(|n| NodeLink::of(&n.id).ok())
            .is_some_and(|l| l.uuid.eq_ignore_ascii_case(&uuid));
        if named {
            found.push((path.to_string(), folder.as_str().to_lowercase()));
        }
    }
    match found.as_slice() {
        [] => Ok(None),
        [(_, folder)] => Ok(Some(folder.clone())),
        _ => Err(unclassed(format!(
            "the graph ref holds node {} in more than one file ({})",
            node.id,
            found
                .iter()
                .map(|(p, _)| p.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Every agent's name, role and `reports_to` as the graph ref commits them:
/// each `.mdkg/agents/<name>.json` blob, and each legacy inline agent of the
/// committed `.mdkg/config.json` without a file of its own (the launcher's
/// precedence), split for the kernel's [`Definition`] record and read by the
/// host's `launcher` ([`LauncherRead`]), which checks the launcher's section.
/// Fails closed: a missing graph ref, a definition whose record or section
/// doesn't validate, a link or folder where a definition should be, or an
/// agent without a role refuses every class.
pub fn committed_agents(
    _held: &GraphReadLock,
    common: &Path,
    prefix: &str,
    tip: &str,
    launcher: Option<LauncherRead>,
) -> Result<Vec<AgentFacts>, EntryError> {
    agent_facts(common, prefix, tip, launcher)
}

// A preview can use the same facts at its pinned commit without creating
// a graph lock. Replacing the ref cannot change that commit's tree.
fn agent_facts(
    common: &Path,
    prefix: &str,
    tip: &str,
    launcher: Option<LauncherRead>,
) -> Result<Vec<AgentFacts>, EntryError> {
    let mut facts: Vec<AgentFacts> = Vec::new();
    if let Some((_, kind, dir)) = tree_item(common, tip, &format!("{prefix}.mdkg/agents"))? {
        if kind != "tree" {
            return Err(unclassed("the graph ref's .mdkg/agents isn't a folder"));
        }
        let listing = git_read(common, &["ls-tree", "-z", &dir])?
            .ok_or_else(|| unclassed("the graph ref's .mdkg/agents isn't a folder"))?;
        for item in listing.split(|b| *b == 0).filter(|i| !i.is_empty()) {
            let item = String::from_utf8_lossy(item);
            let Some((meta, file)) = item.split_once('\t') else {
                return Err(unclassed("can't list the graph ref's agent definitions"));
            };
            let Some(name) = file.strip_suffix(".json") else {
                continue;
            };
            let mut meta = meta.split(' ');
            let (mode, oid) = (meta.next().unwrap_or(""), meta.nth(1).unwrap_or(""));
            if mode != "100644" && mode != "100755" {
                return Err(unclassed(format!(
                    "agent {name}'s definition on the graph ref isn't a file"
                )));
            }
            let what = format!("agent {name}'s definition");
            let value = json_of(&blob(common, oid, &what)?, &what)?;
            let refuse = || unclassed(format!("{what} on the graph ref doesn't validate"));
            let record = Definition::split(name, &value)
                .map_err(|_| refuse())?
                .record;
            if let Some(read) = launcher {
                read(name, &value, false).map_err(|_| refuse())?;
            }
            let role = record
                .role
                .ok_or_else(|| unclassed(format!("agent {name} has no role on the graph ref")))?;
            facts.push(AgentFacts {
                name: name.to_string(),
                role: Some(role.as_str().to_string()),
                reports_to: Some(record.reports_to),
            });
        }
    }
    if let Some((mode, _, oid)) = tree_item(common, tip, &format!("{prefix}.mdkg/config.json"))? {
        // A regular file, never a link whose target reads as JSON.
        if mode != "100644" && mode != "100755" {
            return Err(unclassed("config.json on the graph ref isn't a file"));
        }
        let config = json_of(&blob(common, &oid, "config.json")?, "config.json")?;
        // A config the launcher would reject grants no class.
        if !config.is_object() {
            return Err(unclassed("config.json on the graph ref isn't an object"));
        }
        let inline = match config.get("agents") {
            // `null` is no inline agents, as the launcher reads it.
            None | Some(Value::Null) => None,
            Some(Value::Object(agents)) => Some(agents),
            Some(_) => {
                return Err(unclassed(
                    "config.json's agents on the graph ref isn't an object",
                ));
            }
        };
        for (name, entry) in inline.into_iter().flatten() {
            if name == "defaults" || facts.iter().any(|f| &f.name == name) {
                continue;
            }
            let refuse = || {
                unclassed(format!(
                    "inline agent {name} on the graph ref doesn't validate"
                ))
            };
            let record = Definition::split_inline(name, entry)
                .map_err(|_| refuse())?
                .record;
            if let Some(read) = launcher {
                read(name, entry, true).map_err(|_| refuse())?;
            }
            let role = record.role.ok_or_else(refuse)?;
            facts.push(AgentFacts {
                name: name.clone(),
                role: Some(role.as_str().to_string()),
                reports_to: Some(record.reports_to),
            });
        }
    }
    Ok(facts)
}

/// The agents among `names` whose saved launcher spec (`state::load`) runs
/// with another `role` or `reports_to` than `agents` commits, as
/// `<agent>.<field>`: an op relying on one is refused rather than classed
/// either way.
fn spec_mismatches(
    run_dir: &Path,
    agents: &[AgentFacts],
    names: &[&str],
) -> Result<Vec<String>, EntryError> {
    let mut out = Vec::new();
    for name in names {
        let Some(committed) = agents.iter().find(|a| a.name == *name) else {
            continue;
        };
        let saved = mdkg_session::state::load::<mdkg_session::state::SavedSpec>(run_dir, name)
            .map_err(|_| unclassed(format!("agent {name}'s launcher state can't be read")))?;
        let Some(saved) = saved else {
            continue;
        };
        if committed.role.as_deref() != Some(saved.spec.role.as_str()) {
            out.push(format!("{name}.role"));
        }
        if committed.reports_to.as_deref() != Some(saved.spec.reports_to.as_str()) {
            out.push(format!("{name}.reports_to"));
        }
    }
    Ok(out)
}

/// Whether agent `name`'s turn progress record holds a turn that started and
/// hasn't ended. A record that can't be read refuses (fails closed).
fn turn_running(run_dir: &Path, graph: uuid::Uuid, name: &str) -> Result<bool, EntryError> {
    if mdkg_session::state::check_name(name).is_err() {
        return Ok(false);
    }
    match mdkg_session::progress::inspect(run_dir, graph, name) {
        Ok(record) => Ok(record.is_some_and(|r| r.current.is_some())),
        Err(_) => Err(unclassed(format!(
            "agent {name}'s turn record can't be read"
        ))),
    }
}

/// Why requirement states are unknown: the coordinator store behind them
/// is unavailable (the reader's typed `coord.store_failed`).
pub fn requirement_states_unknown(e: &dyn std::fmt::Display) -> mdkg_format::Diagnostic {
    mdkg_format::Diagnostic::error(
        Code::CoordStoreFailed,
        format!("the coordinator store is unavailable, so requirement states are unknown: {e}"),
    )
}

/// The requirement-state reader for the graph `repo` opened, through the
/// repository's own checks (its open refuses a nested repository git skipped,
/// so the outer store is never read), then read-only. Any failure is the
/// reader's typed `coord.store_failed`.
#[allow(clippy::result_large_err)]
pub fn requirement_reader(
    repo: &Repo,
) -> Result<entries::reads::RequirementStateReader, mdkg_format::Diagnostic> {
    let path = git::store_path(&repo.top).map_err(|e| requirement_states_unknown(&e))?;
    crate::store::unreachable_store(&path).map_err(|e| requirement_states_unknown(&e))?;
    entries::reads::RequirementStateReader::open_at(&path)
}

/// The node a typed handle names (a full id, a legacy id, a unique
/// prefix or a title fragment), with the notes naming it when the handle
/// isn't its full id, for the caller to show.
pub fn resolve_node(
    repo: &Repo,
    target: &str,
) -> Result<(IndexNode, Vec<mdkg_format::Diagnostic>), GraphError> {
    let index = checkout_index(repo)?;
    noted_node(&index, target, "id").map(|(n, notes)| (n.clone(), notes))
}

fn checkout_index(repo: &Repo) -> Result<mdkg_graph::Index, GraphError> {
    let config = mdkg_graph::config::load(&repo.root)?;
    mdkg_graph::index::build(&repo.root, &config)
}

fn committed_authority(repo: &Repo, tip: String) -> Result<Authority, GraphError> {
    let root = repo.prefix.trim_end_matches('/');
    let dir = mdkg_graph::graphref::dir_in(&repo.top, root).map_err(|e| {
        GraphError::failure(
            Code::parse(e.code).unwrap_or(Code::GraphAuthorityInvalid),
            e.message,
        )
    })?;
    crate::graph_ref::committed_graph(&repo.root, &repo.top, &tip, root, &dir)
        .map(|(config, index)| (config, index, Some(tip)))
}

/// Only a split checkout needs a second index.
pub(crate) fn requirement_authority(repo: &Repo) -> Result<Option<mdkg_graph::Index>, GraphError> {
    if repo.refs.is_some() {
        return Ok(None);
    }
    let Some(tip) = graph_commit(&repo.top, &repo.prefix)
        .map_err(|why| GraphError::failure(Code::GraphAuthorityInvalid, why))?
    else {
        return Ok(None);
    };
    let (_, graph, _) = committed_authority(repo, tip)?;
    Ok(Some(graph))
}

/// The gate's graph-first lookup for a whole listing. Keep nodes unique
/// to the checkout as the same fallback that resolve_graph_first provides.
pub(crate) fn requirement_view(
    repo: &Repo,
    local: mdkg_graph::Index,
) -> Result<mdkg_graph::Index, GraphError> {
    if local.graph_id.is_none() {
        return Ok(local);
    }
    let Some(graph) = requirement_authority(repo)? else {
        return Ok(local);
    };
    let mut extra: Vec<_> = local
        .nodes
        .into_iter()
        .filter(|n| {
            !graph.contains(&n.qid)
                && mdkg_format::NodeId::parse(&n.id)
                    .is_ok_and(|id| graph.by_uuid(id.uuid()).is_none())
        })
        .collect();
    if extra.is_empty() {
        return Ok(graph);
    }
    let mut nodes = graph.nodes;
    nodes.append(&mut extra);
    Ok(mdkg_graph::Index::assemble_in(
        nodes,
        graph.workspaces,
        graph.graph_id,
    ))
}

/// `e`, when it says a handle names no node, saying where the handle was
/// looked for ([`RepoEnv::resolve_graph_first`]): the handle itself when it's
/// a full canonical id, which carries no typed text, and "that handle"
/// otherwise, as every unresolved handle reported, quoting nothing typed. Its
/// hint stays.
fn not_in(mut e: GraphError, handle: &str, places: &str) -> GraphError {
    if e.code() == Code::NodeNotFound {
        let named = if is_full_id(handle) {
            handle
        } else {
            "that handle"
        };
        e.diagnostic.message = format!("no node matches {named} {places}");
    }
    e
}

/// A node body's requirements as the gate judges them
/// ([`RepoEnv::resolve_graph_first`]), including retirement status.
fn judged(body: &str) -> Vec<(String, bool)> {
    mdkg_graph::requirements::parse(body)
        .requirements
        .into_iter()
        .map(|r| (r.digest(), r.retired))
        .collect()
}

/// [`resolve_noted`](mdkg_index::resolve::resolve_noted)'s node, with its
/// notes for the caller to show.
pub fn noted_node<'a>(
    index: &'a mdkg_graph::Index,
    handle: &str,
    label: &str,
) -> Result<(&'a IndexNode, Vec<mdkg_format::Diagnostic>), GraphError> {
    use mdkg_graph::resolve::Resolution;
    use mdkg_index::resolve::{handle_error, resolve_noted};
    let (resolved, notes) = resolve_noted(index, handle, None);
    match resolved {
        Resolution::Ok(qid) => {
            let node = index
                .get(&qid)
                .ok_or_else(crate::leases::repo::no_node_matches)?;
            Ok((node, notes))
        }
        other => Err(handle_error(index, label, handle, &other, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reader opens through the repository's checks, so a nested
    /// repository git skipped (its HEAD gone) never reads the store of the
    /// repository around it.
    #[test]
    fn the_requirement_reader_never_reads_an_outer_store() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-req-reader-{}", mdkg_format::Uuid7::now()));
        let inner = dir.join("inner");
        std::fs::create_dir_all(inner.join(".mdkg")).expect("dir");
        std::fs::write(
            inner.join(".mdkg/config.json"),
            serde_json::json!({"schema_version": 3, "format_version": "0.7",
                   "graph_id": "0192f3a0-0000-7000-8000-000000000000"})
            .to_string(),
        )
        .expect("config");
        crate::test_git::init(&dir, "main");
        drop(Store::open_for_repo(&dir, 1_000).expect("outer store"));
        crate::test_git::init(&inner, "main");
        drop(Store::open_for_repo(&inner, 1_000).expect("inner store"));
        // Refused while git skips it. No config-file inputs: no git read
        // is cached across the two opens.
        std::fs::rename(inner.join(".git/HEAD"), inner.join(".git/HEAD.away")).expect("move HEAD");
        let e = match Repo::open(&inner, None, None) {
            Ok(repo) => requirement_reader(&repo).expect_err("skipped"),
            Err(e) => requirement_states_unknown(&e),
        };
        assert_eq!(e.code, Code::CoordStoreFailed);
        std::fs::rename(inner.join(".git/HEAD.away"), inner.join(".git/HEAD"))
            .expect("restore HEAD");
        let repo = Repo::open(&inner, None, None).expect("the inner repository");
        let reader = requirement_reader(&repo).expect("the inner store");
        assert!(
            reader
                .states(".mdkg", "task-0192f3a4-0000-7000-8000-00000000c104")
                .expect("states")
                .is_empty()
        );
        drop(reader);
        std::fs::remove_dir_all(&dir).ok();
    }
}
