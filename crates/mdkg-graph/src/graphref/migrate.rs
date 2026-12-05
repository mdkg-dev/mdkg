//! Crash-safe fsynced migration journal for `mdkg graph migrate-ref`
//! (`<common>/mdkg/graph/migrating-ref.json`, MDKG-MIGRATE-REF-077 R2).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use mdkg_format::program::BIN;
use serde_json::{Value, json};

use super::Error;
use crate::{GraphError, refwrite};

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new("graph.io", e.to_string())
    }
}
impl From<refwrite::Error> for Error {
    fn from(e: refwrite::Error) -> Self {
        Self::new(e.code(), e.to_string())
    }
}
impl From<GraphError> for Error {
    fn from(e: GraphError) -> Self {
        Self::new("graph.authority_invalid", e.to_string())
    }
}

/// File name of the durable ref-migration journal under `<common>/mdkg/graph/`.
pub const MIGRATING_FILE: &str = "migrating-ref.json";

/// Current schema version of `migrating-ref.json`.
pub const JOURNAL_VERSION: u32 = 1;

/// Upper bound on a migration journal file size (64 KiB).
pub const MAX_JOURNAL_BYTES: u64 = 64 * 1024;

/// One git config key updated by a ref migration, with its expected pre- and
/// post-migration values for idempotent replay and divergence detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigExpectation {
    pub key: String,
    /// `None` when the key was unset before migration (e.g. `mdkg.graph.remoteRef`).
    pub old: Option<String>,
    pub new: String,
}

/// Durable intent journal persisted before the first Git ref or config write
/// during `mdkg graph migrate-ref` (R2, Q7A).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationJournal {
    pub version: u32,
    pub mode: String,
    pub from: String,
    pub to: String,
    pub oid: String,
    pub config: Vec<ConfigExpectation>,
    /// Single-component admin directory name under `<common>/worktrees/` for
    /// the registered graph checkout whose symbolic `HEAD` points at `from`.
    pub worktree_admin: Option<String>,
    /// Expected symbolic `HEAD` target before migration (equals `from`).
    pub symbolic_head: Option<String>,
    /// Pinned `mdkg.graph.remoteRef` value when `mdkg.graph.remote` was set
    /// and `mdkg.graph.remoteRef` was unset (Decision Q7A).
    pub pin_remote_ref: Option<String>,
}

/// Read-only path to `<common>/mdkg/graph/migrating-ref.json` (creates nothing).
pub fn journal_path(common: &Path) -> PathBuf {
    common.join("mdkg").join("graph").join(MIGRATING_FILE)
}

/// Reads and validates `<common>/mdkg/graph/migrating-ref.json` without
/// creating any directory or file. Returns `Ok(None)` when absent.
pub fn read_journal(common: &Path) -> Result<Option<MigrationJournal>, Error> {
    let path = journal_path(common);
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(Error::new(
                "graph.migrating_ref",
                format!("{} can't be read: {e}", path.display()),
            ));
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::new(
            "graph.migrating_ref",
            format!("{} isn't a plain single-link file", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_JOURNAL_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(Error::new(
            "graph.migrating_ref",
            format!("{} exceeds {MAX_JOURNAL_BYTES} bytes", path.display()),
        ));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
        Error::new(
            "graph.migrating_ref",
            format!("{} is malformed: {e}", path.display()),
        )
    })?;
    let journal = parse_journal(&value)?;
    validate_journal(&journal)?;
    Ok(Some(journal))
}

fn parse_journal(value: &Value) -> Result<MigrationJournal, Error> {
    const ALLOWED: &[&str] = &[
        "version",
        "mode",
        "from",
        "to",
        "oid",
        "config",
        "worktree_admin",
        "symbolic_head",
        "pin_remote_ref",
    ];
    let bad = |why: &str| Error::new("graph.migrating_ref", format!("migrating-ref.json: {why}"));
    let obj = value
        .as_object()
        .ok_or_else(|| bad("expected JSON object"))?;
    for key in obj.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(bad(&format!("unknown field {key:?}")));
        }
    }
    let req_str = |k: &str| -> Result<String, Error> {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad(&format!("missing or invalid string field {k:?}")))
    };
    let opt_str = |k: &str| -> Result<Option<String>, Error> {
        match obj.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(bad(&format!("invalid optional string field {k:?}"))),
        }
    };
    let version = obj
        .get("version")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| bad("missing or invalid integer field \"version\""))?;
    let config_arr = obj
        .get("config")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("missing or invalid array field \"config\""))?;
    let mut config = Vec::with_capacity(config_arr.len());
    for entry in config_arr {
        let entry_obj = entry
            .as_object()
            .ok_or_else(|| bad("config entry must be a JSON object"))?;
        for k in entry_obj.keys() {
            if !matches!(k.as_str(), "key" | "old" | "new") {
                return Err(bad(&format!("unknown config entry field {k:?}")));
            }
        }
        let key = entry_obj
            .get("key")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad("config entry missing string \"key\""))?;
        let old = match entry_obj.get("old") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(bad("config entry invalid \"old\"")),
        };
        let new = entry_obj
            .get("new")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| bad("config entry missing string \"new\""))?;
        config.push(ConfigExpectation { key, old, new });
    }
    Ok(MigrationJournal {
        version,
        mode: req_str("mode")?,
        from: req_str("from")?,
        to: req_str("to")?,
        oid: req_str("oid")?,
        config,
        worktree_admin: opt_str("worktree_admin")?,
        symbolic_head: opt_str("symbolic_head")?,
        pin_remote_ref: opt_str("pin_remote_ref")?,
    })
}

fn to_json_value(j: &MigrationJournal) -> Value {
    let config: Vec<Value> = j
        .config
        .iter()
        .map(|c| {
            json!({
                "key": c.key,
                "old": c.old,
                "new": c.new,
            })
        })
        .collect();
    json!({
        "version": j.version,
        "mode": j.mode,
        "from": j.from,
        "to": j.to,
        "oid": j.oid,
        "config": config,
        "worktree_admin": j.worktree_admin,
        "symbolic_head": j.symbolic_head,
        "pin_remote_ref": j.pin_remote_ref,
    })
}

fn validate_journal(j: &MigrationJournal) -> Result<(), Error> {
    let bad = |why: &str| Error::new("graph.migrating_ref", format!("migrating-ref.json: {why}"));
    if j.version != JOURNAL_VERSION {
        return Err(bad("unsupported version"));
    }
    if !matches!(j.mode.as_str(), "ref" | "checkout") {
        return Err(bad("invalid mode"));
    }
    if !j.from.starts_with("refs/heads/")
        || !j.to.starts_with("refs/heads/")
        || !mdkg_git::check_ref_format(&j.from)
        || !mdkg_git::check_ref_format(&j.to)
        || j.from == j.to
    {
        return Err(bad("invalid from/to refs"));
    }
    if !matches!(j.oid.len(), 40 | 64) || !j.oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad("invalid oid"));
    }
    if j.worktree_admin.is_some() != j.symbolic_head.is_some() {
        return Err(bad("worktree_admin and symbolic_head must match"));
    }
    Ok(())
}

/// Atomically writes `<common>/mdkg/graph/migrating-ref.json`: temp file with
/// `O_EXCL | O_NOFOLLOW`, `fsync`, rename into place, and `sync_dir`.
pub fn write_journal(common: &Path, journal: &MigrationJournal) -> Result<(), Error> {
    validate_journal(journal)?;
    let dir = refwrite::graph_dir(common)?;
    let bytes = serde_json::to_vec_pretty(&to_json_value(journal))
        .map_err(|e| Error::new("graph.io", format!("serialize migrating-ref.json: {e}")))?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(Error::new(
            "graph.io",
            format!("migrating-ref.json exceeds {MAX_JOURNAL_BYTES} bytes"),
        ));
    }
    let tmp = dir.join(format!(
        ".migrating-ref.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&tmp)?;
    let write_res = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    let target = dir.join(MIGRATING_FILE);
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    sync_dir(&dir)?;
    Ok(())
}

/// Removes `<common>/mdkg/graph/migrating-ref.json` and syncs its parent dir.
pub fn remove_journal(common: &Path) -> Result<(), Error> {
    let path = journal_path(common);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

fn migrating_error(j: &MigrationJournal) -> Error {
    Error::new(
        "graph.migrating_ref",
        format!(
            "a graph ref migration ({} -> {}) is part-way through; run `{BIN} graph \
             migrate-ref` to finish it",
            j.from, j.to
        ),
    )
}

/// Refuses normal graph operations while an interrupted ref migration journal
/// exists (R2).
pub fn ensure_not_migrating(common: &Path) -> Result<(), Error> {
    if let Some(j) = read_journal(common)? {
        return Err(migrating_error(&j));
    }
    Ok(())
}

/// Like [`ensure_not_migrating`], except in checkout mode (`ref_mode == false`),
/// an unreadable `<common>/mdkg` directory (`PermissionDenied`) does not report
/// `graph.migrating_ref`, leaving checkout mode's coordinator store layer to
/// surface `coord.store_failed` or read-only fallbacks.
pub fn ensure_not_migrating_for(common: &Path, ref_mode: bool) -> Result<(), Error> {
    if ref_mode {
        return ensure_not_migrating(common);
    }
    match read_journal(common) {
        Ok(None) => Ok(()),
        Ok(Some(j)) => Err(migrating_error(&j)),
        Err(_)
            if matches!(
                fs::symlink_metadata(common.join("mdkg").join("graph")),
                Err(ref e) if e.kind() == io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}
