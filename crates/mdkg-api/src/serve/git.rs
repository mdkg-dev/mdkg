//! What `git-serve` and its receiving hooks read of the graph (the serve
//! edd's S38, S39 and R125), and the approval they decide from it: the
//! store's machine and placement rows ([`Rows`], opened read-only by
//! [`MachineBook`]), whether a machine may act ([`check_approved`]), and
//! the graph's agents at the graph ref's tip ([`agents`]). The connection
//! itself (the forced command, the host config, the fence, the hook folder
//! and git) is the CLI's `git-serve`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;

use mdkg_coord_sqlite::serve;
use mdkg_format::Code;
use mdkg_graph::{GraphError, graphref};
use mdkg_session::orchestration::Names;
use serde_json::Value;

/// A machine's row in the graph's store (S6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineRow {
    Approved,
    Pending,
    Revoking,
    Revoked,
    Unknown,
}

/// An agent's placement row (S12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementState {
    Placed,
    Retiring,
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub machine: String,
    pub state: PlacementState,
}

/// The store's machine and placement rows. Every call reads again:
/// nothing is cached between calls, so a read after the fence sees a
/// revoke committed before it. [`MachineBook`] is the store's; a test may
/// give its own.
pub trait Rows {
    /// The machine `id`'s row: its state, pending while an enrolment for
    /// it waits, else unknown.
    fn machine(&self, id: &str) -> Result<MachineRow, GraphError>;
    /// The agent's placement, when it has one.
    fn placement(&self, agent: &str) -> Result<Option<Placement>, GraphError>;
}

/// Refuses unless the machine is approved for this graph (S38 step 5),
/// from a fresh read of its row: revoking or revoked is
/// `api.machine_revoked`, an enrolment still waiting `api.machine_pending`,
/// and a machine the graph doesn't know `api.unauthenticated`.
pub fn check_approved(rows: &dyn Rows, machine: &str) -> Result<(), GraphError> {
    match rows.machine(machine)? {
        MachineRow::Approved => Ok(()),
        MachineRow::Revoking | MachineRow::Revoked => Err(GraphError::conflict(
            Code::ApiMachineRevoked,
            "this machine's key was revoked for this graph",
        )),
        MachineRow::Pending => Err(GraphError::conflict(
            Code::ApiMachinePending,
            "this machine's enrolment waits for a person to approve it",
        )),
        MachineRow::Unknown => Err(GraphError::usage(
            Code::ApiUnauthenticated,
            "this machine isn't enrolled in this graph",
        )),
    }
}

/// serve-store's machine and placement rows, through one read-only
/// connection to the graph's store. Each call is its own query, so the
/// reads before and after the fence see what's committed then (S38 steps
/// 5 and 6): nothing is cached between calls.
pub struct MachineBook {
    conn: rusqlite::Connection,
}

impl std::fmt::Debug for MachineBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineBook").finish_non_exhaustive()
    }
}

fn store_failed(e: impl std::fmt::Display) -> GraphError {
    GraphError::failure(Code::CoordStoreFailed, format!("can't read the store: {e}"))
}

impl MachineBook {
    /// Opens the store in the git folder `common` read-only, refusing one
    /// whose versions aren't this build's (R125): git-serve never upgrades
    /// a store, and can't read a newer one.
    pub fn open(common: &Path) -> Result<Self, GraphError> {
        use rusqlite::OptionalExtension;
        let path = common.join("mdkg").join("coord.sqlite");
        let conn = mdkg_coord_sqlite::Store::open_raw_read_only(&path)
            .map_err(store_failed)?
            .ok_or_else(|| {
                GraphError::not_found(
                    Code::ApiUnauthenticated,
                    "this graph has no store, so no machine is enrolled",
                )
            })?;
        let read = |key: &str| -> Result<Option<String>, rusqlite::Error> {
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .optional()
        };
        let schema = read("schema").map_err(store_failed)?.unwrap_or_default();
        let label = match read("msg_schema").map_err(store_failed)? {
            Some(m) => format!("{schema}+msg{m}"),
            None => schema,
        };
        let build = mdkg_coord_sqlite::build_label();
        if label != build {
            return Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!(
                    "the store is at {label} and this build reads {build}; git-serve never upgrades it"
                ),
            ));
        }
        Ok(Self { conn })
    }
}

impl Rows for MachineBook {
    fn machine(&self, id: &str) -> Result<MachineRow, GraphError> {
        if let Some(m) = serve::machine(&self.conn, id).map_err(store_failed)? {
            return Ok(match m.state {
                serve::MachineState::Approved => MachineRow::Approved,
                serve::MachineState::Revoking => MachineRow::Revoking,
                serve::MachineState::Revoked => MachineRow::Revoked,
            });
        }
        let now = mdkg_format::time::now_ms();
        let pending = serve::pending(&self.conn, now).map_err(store_failed)?;
        Ok(if pending.iter().any(|p| p.machine_id == id) {
            MachineRow::Pending
        } else {
            MachineRow::Unknown
        })
    }

    fn placement(&self, agent: &str) -> Result<Option<Placement>, GraphError> {
        Ok(serve::placement(&self.conn, agent)
            .map_err(store_failed)?
            .map(|p| Placement {
                machine: p.machine_id,
                state: match p.state {
                    serve::PlacementState::Placed => PlacementState::Placed,
                    serve::PlacementState::Retiring => PlacementState::Retiring,
                    serve::PlacementState::Retired => PlacementState::Released,
                },
            }))
    }
}

/// The main ref when `mdkg.mainRef` is unset.
pub const DEFAULT_MAIN_REF: &str = "refs/heads/main";

/// Every ref the main ref stands for, all protected (Terra #11168): the
/// resolved ref, and when it resolves to a remote-tracking
/// `refs/remotes/<remote>/<name>`, the local branches it could mean,
/// `refs/heads/<name>` and `refs/heads/<remote>/<name>`. Its protection
/// doesn't depend on how it resolves.
pub fn protected_main(main_ref: &str) -> Vec<String> {
    let mut refs = vec![main_ref.to_owned()];
    if let Some(remote) = main_ref.strip_prefix("refs/remotes/") {
        refs.push(format!("refs/heads/{remote}"));
        if let Some((_, name)) = remote.split_once('/') {
            refs.push(format!("refs/heads/{name}"));
        }
    }
    refs.dedup();
    refs
}

/// The graph's agents at the graph ref's tip, as the hooks need them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agents {
    pub names: Names,
    /// Each defined agent and whether it's retired.
    pub defined: BTreeMap<String, bool>,
    /// Refs no push may move whatever the pattern says: the main ref and
    /// the graph ref.
    pub protected: Vec<String>,
    /// The main ref, full: a pushed branch's net change is taken against
    /// it.
    pub main_ref: String,
    /// The graph-owned folders, repository-relative (`graphref::
    /// graph_paths_dir`): no pushed commit may change a path in one. A
    /// part named `.mdkg` anywhere is refused besides (S42).
    pub graph_folders: Vec<String>,
}

impl Agents {
    /// From the committed config and agent definitions, as
    /// `mdkg_graph::graphref::Authority` holds them, with the root graph
    /// folder `.mdkg` alone until the caller sets the folders.
    pub fn from_authority<'a>(
        config: &Value,
        definitions: impl IntoIterator<Item = (&'a String, &'a Value)>,
        protected: Vec<String>,
    ) -> Result<Self, GraphError> {
        let names = Names::from_config(config)
            .map_err(|e| GraphError::usage(Code::ConfigInvalid, e.to_string()))?;
        let defined = definitions
            .into_iter()
            .map(|(name, def)| {
                let retired = def.get("retired").and_then(Value::as_bool) == Some(true);
                (name.clone(), retired)
            })
            .collect();
        Ok(Self {
            names,
            defined,
            protected,
            main_ref: DEFAULT_MAIN_REF.to_owned(),
            graph_folders: vec![mdkg_graph::committed::DEFAULT_DIR.to_owned()],
        })
    }
}

/// g-core's `graphref::authority()` at the graph ref's tip (S39: never a
/// working tree's or main's), read in the main checkout of the repository
/// whose git folder is `git_dir`, with the pins naming that checkout and
/// its git folder outright. A bare repository has no checkout for it, and
/// a clone with no graph ref no tip, so both are refused.
pub fn agents(git_dir: &Path) -> Result<Agents, GraphError> {
    let top = git_dir
        .parent()
        .filter(|_| git_dir.file_name() == Some(OsStr::new(".git")))
        .ok_or_else(|| {
            GraphError::usage(
                Code::ApiUnsupported,
                "a bare repository has no checkout to read the graph's agents in; list the repository's main checkout",
            )
        })?
        .to_path_buf();
    graphref::with_git_trust(Some(git_dir.to_path_buf()), Some(top.clone()), || {
        let graph = graphref::resolve(&top)
            .map_err(graph_refusal)?
            .ok_or_else(|| {
                GraphError::not_found(
                    Code::GraphRefMissing,
                    "the repository has no graph ref; git-serve reads the agents only from its tip",
                )
            })?;
        let authority = graphref::authority(&top).map_err(graph_refusal)?;
        let graph_folders = graph_folders(&top, &graph, &authority)?;
        // `mdkg.mainRef` unset is `main`, as mdkg-git's main_ref has it,
        // so an agent named `main` under an `{agent}` pattern still
        // can't move it (#11064).
        let main_ref = graph
            .main_ref
            .clone()
            .unwrap_or_else(|| DEFAULT_MAIN_REF.to_owned());
        let mut agents = Agents::from_authority(
            &authority.config,
            authority.definitions.iter().map(|(n, d)| (n, &d.value)),
            [vec![graph.name], protected_main(&main_ref)].concat(),
        )?;
        agents.main_ref = main_ref;
        agents.graph_folders = graph_folders;
        Ok(agents)
    })
}

/// Every folder a graph recorded on this graph ref owns, repository-
/// relative (Terra #10862): for each graph root, its folder (the `.dir`
/// record, else `.mdkg`) and its committed workspaces' folders, as
/// `graphref::graph_paths_dir` gives them. A nested graph's config is read
/// at the same tip; one that can't be read refuses the push, since its
/// folders would be unknown. Graphs recorded on another graph ref have no
/// tip here: only a `.mdkg` part covers theirs.
fn graph_folders(
    top: &Path,
    graph: &graphref::GraphRef,
    authority: &graphref::Authority,
) -> Result<Vec<String>, GraphError> {
    let folder_of = |id: &str| {
        graph
            .graph_dirs
            .get(id)
            .cloned()
            .unwrap_or_else(|| mdkg_graph::committed::DEFAULT_DIR.to_owned())
    };
    let mut roots: BTreeMap<String, String> = graph
        .graph_ids
        .iter()
        .map(|id| {
            let root =
                graphref::normalize_root(graph.graph_roots.get(id).map_or("", String::as_str));
            (root, folder_of(id))
        })
        .collect();
    // The authority's own graph, at the repository root, recorded or not.
    roots.insert(String::new(), folder_of(&authority.graph_id));
    let mut folders = Vec::new();
    for (root, dir) in roots {
        let config = if root.is_empty() {
            authority.config.clone()
        } else {
            graphref::authority_in(top, &root)
                .map_err(graph_refusal)?
                .config
        };
        let config = mdkg_graph::config::from_snapshot(config)
            .map_err(|e| GraphError::failure(Code::GraphAuthorityInvalid, e.to_string()))?;
        for path in graphref::graph_paths_dir(&config, &dir).map_err(graph_refusal)? {
            let path = if root.is_empty() {
                path
            } else {
                format!("{root}/{path}")
            };
            if !folders.contains(&path) {
                folders.push(path);
            }
        }
    }
    folders.sort();
    Ok(folders)
}

fn graph_refusal(e: graphref::Error) -> GraphError {
    GraphError::failure(
        Code::parse(e.code).unwrap_or(Code::GraphAuthorityInvalid),
        e.message,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mdkg_coord_sqlite::serve;
    use mdkg_format::Code;

    use super::{
        GraphError, MachineBook, MachineRow, Placement, PlacementState, Rows, check_approved,
    };

    const M: &str = "01a188d0-835c-77be-b7fc-5bd4eb5d46d7";

    /// A folder standing for a repository's git folder, removed after.
    struct Tmp(PathBuf);

    impl Drop for Tmp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn tempdir() -> Tmp {
        let dir =
            std::env::temp_dir().join(format!("mdkg-git-serve-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).expect("dir");
        Tmp(dir)
    }

    /// A store at this build's versions, with only its `meta` table.
    fn store(dir: &Tmp) -> rusqlite::Connection {
        std::fs::create_dir_all(dir.0.join("mdkg")).expect("mkdir");
        let db = dir.0.join("mdkg").join("coord.sqlite");
        let build = mdkg_coord_sqlite::build_label();
        let (schema, mail) = build.split_once("+msg").expect("label");
        let conn = rusqlite::Connection::open(&db).expect("db");
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .expect("meta");
        conn.execute(
            "INSERT INTO meta VALUES ('schema', ?1), ('msg_schema', ?2)",
            [schema, mail],
        )
        .expect("rows");
        conn
    }

    #[test]
    fn the_store_is_read_only_and_must_be_this_builds() {
        let dir = tempdir();
        assert_eq!(
            MachineBook::open(&dir.0).expect_err("none").diagnostic.code,
            Code::ApiUnauthenticated
        );
        let conn = store(&dir);
        MachineBook::open(&dir.0).expect("this build's store");
        conn.execute("UPDATE meta SET value = '999' WHERE key = 'schema'", [])
            .expect("newer");
        let r = MachineBook::open(&dir.0).expect_err("newer");
        assert_eq!(r.diagnostic.code, Code::CoordStoreFailed);
        assert!(
            r.diagnostic.message.contains("never upgrades"),
            "{}",
            r.diagnostic.message
        );
        let v: String = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                r.get(0)
            })
            .expect("read");
        assert_eq!(v, "999", "git-serve left the store as it was");
    }

    /// The book reads serve-store's rows read-only: each machine state, a
    /// pending enrolment, an unknown id, and each placement state; a row
    /// that changes between reads is seen (S38 steps 5 and 6).
    #[test]
    fn the_book_reads_serve_stores_rows() {
        let dir = tempdir();
        let mut conn = store(&dir);
        let tx = conn.transaction().expect("tx");
        serve::create(&tx).expect("serve tables");
        tx.commit().expect("commit");
        let machine = |id: &str, name: &str, state: &str| {
            conn.execute(
                "INSERT INTO machines (machine_id, name, public_key, fingerprint, state, groups, launcher)
                 VALUES (?1, ?2, 'k', 'f', ?3, '[]', ?2)",
                [id, name, state],
            )
            .expect("machine");
        };
        const R: &str = "01a18a09-0804-7e91-b5a9-7c454dd43cc1";
        const P: &str = "01a18a09-0804-7e91-b5a9-7c454dd43cc2";
        machine(M, "m", "approved");
        machine(R, "r", "revoked");
        conn.execute(
            "INSERT INTO pending (pending_id, machine_id, public_key, fingerprint, name, commitment, ns, requested_ms, expires_ms)
             VALUES ('p1', ?1, 'k', 'f', 'p', 'c', 'n', 0, 9999999999999)",
            [P],
        )
        .expect("pending");
        for (agent, state) in [("a", "placed"), ("b", "retiring"), ("c", "retired")] {
            conn.execute(
                "INSERT INTO placements (agent, machine_id, source, state, since_ms)
                 VALUES (?1, ?2, 'claimed', ?3, 0)",
                [agent, M, state],
            )
            .expect("placement");
        }

        let book = MachineBook::open(&dir.0).expect("book");
        assert_eq!(book.machine(M).expect("m"), MachineRow::Approved);
        assert_eq!(book.machine(R).expect("r"), MachineRow::Revoked);
        assert_eq!(book.machine(P).expect("p"), MachineRow::Pending);
        assert_eq!(
            book.machine("01a18a09-0804-7e91-b5a9-7c454dd43cc3")
                .expect("u"),
            MachineRow::Unknown
        );
        let state = |agent: &str| book.placement(agent).expect("placement").map(|p| p.state);
        assert_eq!(state("a"), Some(PlacementState::Placed));
        assert_eq!(state("b"), Some(PlacementState::Retiring));
        assert_eq!(state("c"), Some(PlacementState::Released));
        assert_eq!(state("d"), None);
        assert_eq!(book.placement("a").expect("a").expect("row").machine, M);
        // Revocation's first phase commits between two reads: the second sees it.
        conn.execute(
            "UPDATE machines SET state = 'revoking' WHERE machine_id = ?1",
            [M],
        )
        .expect("revoke");
        assert_eq!(book.machine(M).expect("m"), MachineRow::Revoking);
        assert_eq!(
            check_approved(&book, M)
                .expect_err("revoking")
                .diagnostic
                .code,
            Code::ApiMachineRevoked
        );
    }

    /// One machine row, as a test's [`Rows`].
    struct Row(MachineRow);

    impl Rows for Row {
        fn machine(&self, _: &str) -> Result<MachineRow, GraphError> {
            Ok(self.0)
        }

        fn placement(&self, _: &str) -> Result<Option<Placement>, GraphError> {
            Ok(None)
        }
    }

    #[test]
    fn approval_maps_each_row_to_its_code() {
        for (row, code) in [
            (MachineRow::Revoking, Some(Code::ApiMachineRevoked)),
            (MachineRow::Revoked, Some(Code::ApiMachineRevoked)),
            (MachineRow::Pending, Some(Code::ApiMachinePending)),
            (MachineRow::Unknown, Some(Code::ApiUnauthenticated)),
            (MachineRow::Approved, None),
        ] {
            assert_eq!(
                check_approved(&Row(row), M)
                    .err()
                    .map(|e| e.diagnostic.code),
                code,
                "{row:?}"
            );
        }
    }
}
