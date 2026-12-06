//! Coordinator snapshot and verification operations, alongside the upgrade
//! copies managed by `store snapshots` and `store restore`.

use std::path::Path;

use mdkg_coord_sqlite::StoreError;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::chain::Done;
use crate::store::store_error;
use mdkg_format::time::rfc3339;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotRecord {
    /// The copy's path.
    pub path: String,
    /// Its schema and mail schema, as the store had them when copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_schema: Option<String>,
    /// Whether `store restore` would take it: a copy of this repository's
    /// store.
    pub restorable: bool,
    /// `fsync` when the copy was synced with a plain fsync only (the
    /// `MDKG_STORE_PLAIN_FSYNC` override): a weaker guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barrier: Option<String>,
    pub bytes: u64,
    /// When it was written, RFC 3339 UTC.
    pub written: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotsData {
    /// The repository's coordinator store.
    pub store: String,
    /// Its copies, oldest first.
    pub snapshots: Vec<SnapshotRecord>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RestoreData {
    /// The store restored.
    pub store: String,
    /// The copy it was restored from.
    pub restored_from: String,
    /// The store's versions before and after (`2+msg3`: schema 2, mail
    /// schema 3).
    pub replaced: String,
    pub restored: String,
    /// A copy of the store as it was just before, which `store restore`
    /// takes too.
    pub previous: String,
}

/// `store snapshots`'s request: it takes no arguments.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotsRequest {}

/// `store restore`'s request.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RestoreRequest {
    /// The copy: a path relative to the caller's folder, or a file name
    /// beside the store.
    pub snapshot: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRequest {
    /// New file outside the live store directory, relative to the caller or absolute.
    pub destination: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerifySnapshotRequest {
    /// A closed standalone coordinator snapshot file.
    pub snapshot: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotData {
    pub path: String,
    pub store: String,
    pub seq: u64,
    pub hash: String,
    /// The publication barrier used by capture. Verification attests the image only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barrier: Option<String>,
}

impl SnapshotData {
    fn new(
        path: &Path,
        head: mdkg_coord_sqlite::snapshot::SnapshotHead,
        barrier: Option<String>,
    ) -> Self {
        Self {
            path: path.display().to_string(),
            store: head.store,
            seq: head.seq,
            hash: head.hash,
            barrier,
        }
    }
}

pub(crate) fn snapshot_op(
    call: &crate::Call,
    req: &SnapshotRequest,
) -> crate::Report<SnapshotData> {
    let run = || {
        let capture =
            mdkg_coord_sqlite::snapshot::CliCapture::for_host().map_err(snapshot_error)?;
        let source = call.folder_store_path()?;
        let destination = call.caller_path(&req.destination)?;
        let captured = capture
            .capture(&source, &destination)
            .map_err(snapshot_error)?;
        let barrier = if captured.weak_sync { "fsync" } else { "full" };
        Ok(SnapshotData::new(
            &captured.path,
            captured.head,
            Some(barrier.into()),
        ))
    };
    run().map_or_else(crate::op::failed, crate::Report::ok)
}

pub(crate) fn verify_snapshot_op(
    call: &crate::Call,
    req: &VerifySnapshotRequest,
) -> crate::Report<SnapshotData> {
    let run = || {
        let path = call.caller_path(&req.snapshot)?;
        let head = mdkg_coord_sqlite::snapshot::verify(&path).map_err(snapshot_error)?;
        Ok(SnapshotData::new(&path, head, None))
    };
    run().map_or_else(crate::op::failed, crate::Report::ok)
}

fn snapshot_error(error: mdkg_coord_sqlite::snapshot::SnapshotError) -> GraphError {
    use mdkg_coord_sqlite::snapshot::Refusal;
    let code = match error.kind {
        Refusal::Host => Code::ApiUnsupported,
        Refusal::Source => Code::StoreSnapshotSource,
        Refusal::Busy => Code::StoreSnapshotBusy,
        Refusal::Recovery => Code::StoreSnapshotRecovery,
        Refusal::Changed => Code::StoreSnapshotChanged,
        Refusal::Filesystem => Code::StoreSnapshotFilesystem,
        Refusal::Destination => Code::StoreSnapshotDestination,
        Refusal::InvalidImage => Code::StoreSnapshotInvalid,
        Refusal::UnsupportedImage => Code::StoreSnapshotUnsupported,
        Refusal::Length => Code::StoreSnapshotLength,
        Refusal::Integrity => Code::StoreSnapshotIntegrity,
        Refusal::Chain => Code::StoreSnapshotChain,
        Refusal::State => Code::StoreSnapshotState,
        Refusal::Deadline => Code::StoreSnapshotDeadline,
        Refusal::Durability => Code::StoreSnapshotDurability,
        Refusal::WritesForbidden => Code::StoreReadOnly,
        Refusal::Io => Code::CoordStoreFailed,
    };
    if matches!(error.kind, Refusal::Busy | Refusal::Destination) {
        GraphError::conflict(code, error.to_string())
    } else {
        GraphError::failure(code, error.to_string())
    }
}

/// The `store.snapshots` operation: [`snapshots`] of the store of the
/// repository holding the call's folder, found with no git process and
/// never opened.
pub(crate) fn snapshots_op(
    call: &crate::Call,
    _req: &SnapshotsRequest,
) -> crate::Report<SnapshotsData> {
    call.folder_store_path()
        .and_then(|store| snapshots(&store))
        .map_or_else(crate::op::failed, crate::Report::ok)
}

/// The `store.restore` operation: [`restore`] of the store of the
/// repository holding the call's folder, which it finds with no git
/// process and never opens, so it works when the store won't. The copy is
/// the caller's path ([`crate::Call::caller_path`]).
pub(crate) fn restore_op(call: &crate::Call, req: &RestoreRequest) -> crate::Report<RestoreData> {
    let ran = (|| {
        let store = call.folder_store_path()?;
        // A bare name from a caller whose folder isn't known can still be
        // a copy beside the store.
        let given = match call.caller_path(&req.snapshot) {
            Ok(given) => Some(given),
            Err(_) if bare(&req.snapshot) => None,
            Err(e) => return Err(e),
        };
        restore(&store, &req.snapshot, given.as_deref())
    })();
    crate::op::done(ran)
}

/// `store snapshots`: the copies beside the coordinator store at `store`.
fn snapshots(store: &Path) -> Result<SnapshotsData, GraphError> {
    let snapshots = mdkg_coord_sqlite::backups(store)
        .map_err(store_error)?
        .into_iter()
        .map(|b| SnapshotRecord {
            path: b.path.display().to_string(),
            restorable: mdkg_coord_sqlite::copy_of(
                store,
                &b.path,
                b.backup_of.as_deref(),
                b.store_id.as_deref(),
            ),
            schema: b.schema,
            msg_schema: b.msg_schema,
            barrier: b.barrier,
            bytes: b.bytes,
            written: rfc3339(b.modified_ms),
        })
        .collect();
    Ok(SnapshotsData {
        store: store.display().to_string(),
        snapshots,
    })
}

/// Whether `copy` is a bare file name, which can name a copy beside the
/// store.
fn bare(copy: &str) -> bool {
    Path::new(copy).components().count() == 1
}

/// `store restore`: puts the copy named `copy` back as the coordinator
/// store at `store`. `given` is that name as a path in the caller's
/// folder, when it has one; a bare file name that isn't there is one of
/// the copies beside the store.
fn restore(store: &Path, copy: &str, given: Option<&Path>) -> Done<RestoreData> {
    let copy = match given {
        Some(given) if given.exists() || !bare(copy) => given.to_path_buf(),
        _ => store.with_file_name(copy),
    };
    let listed = || format!("`{BIN} store snapshots` lists this store's copies");
    // A copy that isn't there is not found (exit 3), not a conflict;
    // any other trouble reading it is the restore's to refuse.
    if std::fs::symlink_metadata(&copy).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Err(GraphError::not_found(
            Code::IoReadFailed,
            "no store copy by that name or path",
        )
        .with_hint(listed()));
    }
    let restored = mdkg_coord_sqlite::restore(store, &copy).map_err(|e| match e {
        StoreError::Restore(_) => {
            GraphError::conflict(Code::CoordStoreFailed, e.to_string()).with_hint(listed())
        }
        other => store_error(other),
    })?;
    let older = (restored.restored != mdkg_coord_sqlite::build_label()).then(|| {
        Diagnostic::warning(
            Code::CoordStoreRestored,
            format!(
                "the restored store ({}) is older than this build ({}): the next command \
                 that opens the store for writing with upgrades allowed copies and upgrades it",
                restored.restored,
                mdkg_coord_sqlite::build_label()
            ),
        )
        .with_hint("reinstall the older build before running anything else here")
    });
    let weak = weak_copies(
        restored.from_barrier.is_some(),
        &restored.from,
        restored.previous_weak,
        &restored.previous,
    );
    Ok((
        RestoreData {
            store: store.display().to_string(),
            restored_from: restored.from.display().to_string(),
            replaced: restored.replaced,
            restored: restored.restored,
            previous: restored.previous.display().to_string(),
        },
        older.into_iter().chain(weak).collect(),
    ))
}

/// A warning naming the copies a restore read or wrote that were synced
/// with a plain fsync only (the `MDKG_STORE_PLAIN_FSYNC` override), a
/// weaker guarantee than the full barrier.
fn weak_copies(
    from_weak: bool,
    from: &Path,
    previous_weak: bool,
    previous: &Path,
) -> Option<Diagnostic> {
    let named: Vec<String> = [(from_weak, from), (previous_weak, previous)]
        .into_iter()
        .filter(|(weak, _)| *weak)
        .map(|(_, p)| p.display().to_string())
        .collect();
    (!named.is_empty()).then(|| {
        Diagnostic::warning(
            Code::CoordStoreRestored,
            format!(
                "synced with a plain fsync only, a weaker guarantee than the full barrier: {}",
                named.join(", ")
            ),
        )
        .with_hint(
            "a power loss can lose such a copy, and the store as it is now may be the only \
             good state: copy it now, without MDKG_STORE_PLAIN_FSYNC, to a file system with a \
             full barrier",
        )
    })
}
