//! Read-side views of the ledger: a node's review rounds, the reads a
//! settled check needs, and the read-only requirement-state reader.

use super::EntryError;
use crate::ledger::NodeLink;
use crate::store::{Store, StoreError};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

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

/// Settlement evidence read once for every node: which nodes have
/// a ledger, and their `ledger.settle`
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
/// Each query takes a scoped snapshot so a cold store stays free of WAL
/// side files. Only the resolved path is kept between reads.
#[derive(Debug)]
pub struct RequirementStateReader {
    path: std::path::PathBuf,
}

/// A stored disposition. Only the graph reader can match it to the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRequirement {
    pub state: String,
    pub digest: Option<String>,
}

pub type ReqStates = HashMap<String, RecordedRequirement>;
/// Each node's dispositions by (graph folder, node uuid).
pub type ReqStatesAll = HashMap<(String, String), ReqStates>;

fn disposition(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, RecordedRequirement)> {
    Ok((
        row.get(0)?,
        RecordedRequirement {
            state: row.get(1)?,
            digest: row.get(2)?,
        },
    ))
}

// P4's interface returns a `Diagnostic` as its error.
#[allow(clippy::result_large_err)]
impl RequirementStateReader {
    /// Read the same settlement evidence as the coordinator's status view.
    pub fn ledger_reads(&self) -> Result<LedgerReads, mdkg_format::Diagnostic> {
        self.scoped(Store::read_ledger)
    }

    /// Resolve the folder first. Only the file itself must not be a link.
    pub fn open_at(path: &std::path::Path) -> Result<Self, mdkg_format::Diagnostic> {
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
        let reader = Self { path };
        reader.read(|_| Ok(()))?;
        Ok(reader)
    }

    fn scoped<T>(
        &self,
        mut f: impl FnMut(&Connection) -> Result<T, EntryError>,
    ) -> Result<T, mdkg_format::Diagnostic> {
        let meta = std::fs::symlink_metadata(&self.path).map_err(|e| unavailable(&e))?;
        if !meta.is_file() {
            return Err(unavailable(&"the store isn't a regular file"));
        }
        Store::with_raw_read_only(&self.path, |conn| Ok(f(conn)))
            .map_err(|e| unavailable(&e))?
            .ok_or_else(|| unavailable(&"the coordinator store is absent"))?
            .map_err(|e| unavailable(&e))
    }

    /// `f` inside one read transaction that first checks the store's
    /// versions, so a store another process upgraded since the open is
    /// reported, never read.
    fn read<T>(
        &self,
        mut f: impl FnMut(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, mdkg_format::Diagnostic> {
        self.scoped(|conn| {
            let tx = conn.unchecked_transaction()?;
            crate::store::check_mail_schema(&tx)?;
            let out = f(&tx)?;
            tx.finish()?;
            Ok(out)
        })
    }

    /// Every node's requirement states in one read, keyed by graph
    /// folder (lowercase, as [`Self::states`] matches it) and node uuid.
    pub fn states_all(&self) -> Result<ReqStatesAll, mdkg_format::Diagnostic> {
        self.read(|tx| {
            let mut stmt = tx.prepare(
                "SELECT entry_id, state, json_extract(data, '$.requirement_digest'),
                        node_uuid, json_extract(data, '$.graph_folder')
                 FROM entries WHERE kind = 'req'",
            )?;
            let mut out = ReqStatesAll::new();
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                if let Some(folder) = row.get::<_, Option<String>>(4)? {
                    let (id, record) = disposition(row)?;
                    out.entry((folder, row.get(3)?))
                        .or_default()
                        .insert(id, record);
                }
            }
            Ok(out)
        })
    }

    /// Each requirement entry's state on the node `node_id` (its canonical
    /// id) in the graph whose node folder is `graph_folder` (as lease keys
    /// spell it, `<folder>#<id>`: `Env::node_folder`), by `R<n>`:
    /// `unverified`, `met`, `unmet` or `waived`. A requirement with no entry
    /// yet, or one recorded without its graph, isn't listed: a requirement
    /// changed while its node wasn't on the graph ref reads as unrecorded
    /// until it changes again once it is. An id that isn't a canonical node
    /// id is `node.bad_id`.
    pub fn states(
        &self,
        graph_folder: &str,
        node_id: &str,
    ) -> Result<ReqStates, mdkg_format::Diagnostic> {
        let node = NodeLink::of(node_id).map_err(|_| {
            mdkg_format::Diagnostic::error(
                mdkg_format::Code::NodeBadId,
                "requirement states are read by a node's canonical id",
            )
        })?;
        let folder = graph_folder.to_lowercase();
        self.read(|tx| {
            let mut stmt = tx.prepare(
                "SELECT entry_id, state, json_extract(data, '$.requirement_digest') FROM entries
                 WHERE node_uuid = ?1 AND kind = 'req'
                   AND json_extract(data, '$.graph_folder') = ?2",
            )?;
            let rows = stmt.query_map(params![node.uuid, folder], disposition)?;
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
