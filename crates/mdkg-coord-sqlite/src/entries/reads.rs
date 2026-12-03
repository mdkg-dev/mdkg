//! Read-side views of the ledger: a node's review rounds, the reads a
//! settled check needs, and the read-only requirement-state reader.

use super::EntryError;
use crate::ledger::NodeLink;
use crate::store::StoreError;
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::BTreeSet;

/// A node's review rounds, as `goal next` reads them: whether one is still
/// open (not `closed`), and the head the latest round reviews.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewRounds {
    /// Whether any review round on the node isn't closed.
    pub open: bool,
    /// The `range.sha` of the node's highest-numbered round, when it has one.
    pub head: Option<String>,
    /// Whether `abandon --branch` closed that round because it dropped the
    /// head ([`Store::abandon_rounds`](crate::store::Store::abandon_rounds)).
    pub abandoned: bool,
}

/// A review entry's stored data, decoded: an error when it isn't a JSON
/// object, so a reader never takes a round it can't read for one that
/// holds nothing.
pub(super) fn round_data(data: &str) -> Result<Value, EntryError> {
    let value: Value = serde_json::from_str(data)?;
    if !value.is_object() {
        return Err(EntryError::Store(StoreError::BadMeta(
            "a review round's data isn't an object".into(),
        )));
    }
    Ok(value)
}

/// One review round with a head, as `abandon --branch` reads them to find
/// the rounds whose heads it orphans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundHead {
    /// The node's UUID, lowercase.
    pub node_uuid: String,
    /// The round's entry id (`V1`).
    pub id: String,
    /// The `range.sha` it reviews.
    pub head: String,
    /// The nodes its range's commits name on a `Task:` line, stored when
    /// the round opened; `None` for a round opened before they were.
    pub tasks: Option<BTreeSet<String>>,
}

/// What a read needs to tell a settled done node from an unsettled one
/// (A29, "A done file that didn't settle reads as unsettled"), read once
/// for every node: which nodes have a ledger, and their `ledger.settle`
/// records.
#[derive(Debug, Clone, Default)]
pub struct LedgerReads {
    /// Lowercase UUIDs of the nodes with any entry, requirements included.
    pub(super) ledger: BTreeSet<String>,
    /// Each node's settle record bodies, newest first, by lowercase UUID.
    pub(super) settles: std::collections::BTreeMap<String, Vec<Value>>,
}

impl LedgerReads {
    /// Whether the node with this UUID has a ledger: any entry, or any
    /// requirement.
    pub fn has_ledger(&self, uuid: &str) -> bool {
        self.ledger.contains(&uuid.to_ascii_lowercase())
    }

    /// The node's settle record bodies, newest first.
    pub fn settles(&self, uuid: &str) -> &[Value] {
        self.settles
            .get(&uuid.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

/// A read-only view of the ledger's requirement states, for P4's `req
/// list` and `pack`: it opens an existing store read-only and never
/// creates, upgrades or writes one. A missing, unreadable, linked or
/// other-version store is `coord.store_failed`, which its callers show as
/// an unknown state. They open it through the repository's checks
/// (`entries::env::requirement_reader`), so a nested repository git skipped
/// never reads the outer store.
///
/// The stated residual (the orchestrator on Terra's #8445, DECISION 2):
/// SQLite's read-only WAL reader may create or update `coord.sqlite-shm`
/// beside the store, which is neither creating nor upgrading a store; it
/// opens `mode=ro`, never `immutable=1`, which could read a torn state
/// while writers run. Where that sidecar can't be made (a folder this
/// user can't write), the open or the read fails as unavailable.
#[derive(Debug)]
pub struct RequirementStateReader {
    conn: Connection,
}

/// Every node's requirement states: by (graph folder, node uuid), then by
/// requirement id (`R1`, ...) to its state.
pub type ReqStatesAll =
    std::collections::HashMap<(String, String), std::collections::HashMap<String, String>>;

// P4's interface returns a `Diagnostic` as its error.
#[allow(clippy::result_large_err)]
impl RequirementStateReader {
    /// The store at `path`, read-only: an existing regular file, never
    /// a link itself (`SQLITE_OPEN_NOFOLLOW` as well as the check before
    /// it). SQLite's NOFOLLOW refuses a link in *any* part of the path, so
    /// the folder is resolved first (`/tmp` and `/var` are links on
    /// macOS, as a projects folder may be) and the store opened by its
    /// real path; only the file itself must not be a link.
    pub fn open_at(path: &std::path::Path) -> Result<Self, mdkg_format::Diagnostic> {
        use rusqlite::OpenFlags;
        let name = path
            .file_name()
            .ok_or_else(|| unavailable(&"the store path names no file"))?;
        let folder = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => std::path::Path::new("."),
        };
        let path = std::fs::canonicalize(folder)
            .map_err(|e| unavailable(&e))?
            .join(name);
        let meta = std::fs::symlink_metadata(&path).map_err(|e| unavailable(&e))?;
        if !meta.is_file() {
            return Err(unavailable(&"the store isn't a regular file"));
        }
        if !crate::store::store_file_present(&path).map_err(|e| unavailable(&e))? {
            return Err(unavailable(&"the coordinator store is absent"));
        }
        crate::managed::fence(&path).map_err(|e| unavailable(&e))?;
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|e| unavailable(&e))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| unavailable(&e))?;
        let reader = Self { conn };
        reader.read(|_| Ok(()))?;
        Ok(reader)
    }

    /// `f` inside one read transaction that first checks the store's
    /// versions, so a store another process upgraded since the open is
    /// reported, never read (Terra's code review #8445).
    fn read<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, mdkg_format::Diagnostic> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| unavailable(&e))?;
        crate::store::check_mail_schema(&tx).map_err(|e| unavailable(&e))?;
        let out = f(&tx).map_err(|e| unavailable(&e))?;
        tx.finish().map_err(|e| unavailable(&e))?;
        Ok(out)
    }

    /// Every node's requirement states in one read, keyed by graph
    /// folder (lowercase, as [`Self::states`] matches it) and node uuid.
    pub fn states_all(&self) -> Result<ReqStatesAll, mdkg_format::Diagnostic> {
        let rows: Vec<(String, Option<String>, String, String)> = self.read(|tx| {
            let mut stmt = tx.prepare(
                "SELECT node_uuid, json_extract(data, '$.graph_folder'), entry_id, state
                 FROM entries WHERE kind = 'req'",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            rows.collect()
        })?;
        let mut out: std::collections::HashMap<_, std::collections::HashMap<_, _>> =
            std::collections::HashMap::new();
        for (uuid, folder, id, state) in rows {
            let Some(folder) = folder else { continue };
            out.entry((folder, uuid)).or_default().insert(id, state);
        }
        Ok(out)
    }

    /// Each requirement entry's state on the node `node_id` (its canonical
    /// id) in the graph whose node folder is `graph_folder` (as lease keys
    /// spell it, `<folder>#<id>`: `Env::node_folder`), by `R<n>`:
    /// `unverified`, `met`, `unmet` or `waived`. A requirement with no
    /// entry yet, or one recorded without its graph, isn't listed: a
    /// requirement changed while its node wasn't on the graph ref reads as
    /// unrecorded until it changes again once it is (Opus's #8780). An id
    /// that isn't a canonical node id is `node.bad_id`.
    pub fn states(
        &self,
        graph_folder: &str,
        node_id: &str,
    ) -> Result<std::collections::HashMap<String, String>, mdkg_format::Diagnostic> {
        let node = NodeLink::of(node_id).map_err(|_| {
            mdkg_format::Diagnostic::error(
                mdkg_format::Code::NodeBadId,
                "requirement states are read by a node's canonical id",
            )
        })?;
        let folder = graph_folder.to_lowercase();
        self.read(|tx| {
            let mut stmt = tx.prepare(
                "SELECT entry_id, state FROM entries
                 WHERE node_uuid = ?1 AND kind = 'req'
                   AND json_extract(data, '$.graph_folder') = ?2",
            )?;
            let rows = stmt.query_map(params![node.uuid, folder], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            rows.collect()
        })
    }
}

fn unavailable(e: &dyn std::fmt::Display) -> mdkg_format::Diagnostic {
    mdkg_format::Diagnostic::error(
        mdkg_format::Code::CoordStoreFailed,
        format!("the coordinator store is unavailable, so requirement states are unknown: {e}"),
    )
}
