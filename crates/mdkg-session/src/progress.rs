//! The supervisor's durable progress records and their reader: one record
//! per agent in `progress/` of the launcher's folder, independent of the
//! agent's saved launcher state. The record's model, its decoding and
//! integrity checks, whether it holds an interrupted admission, the
//! progress folder and the store identity live here, so the kernel reads
//! them without the launcher. The watch's writer (`Locked`), with the
//! record's revisions, its recovery budget and its inline-context limit,
//! stays in mdkg-run's `supervise::progress` (KERNELFIRST C14).

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use mdkg_format::program::BIN;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::RunError;

pub const SCHEMA: &str = "mdkg.supervisor-progress.v3";
pub const PREVIOUS_SCHEMA: &str = "mdkg.supervisor-progress.v2";
pub const LEGACY_SCHEMA: &str = "mdkg.supervisor-progress.v1";
pub const CAP: u64 = 256 * 1024;
const CODE: &str = "run.progress_invalid";
pub const INTERRUPTED: &str = "run.turn_interrupted";
// Dot-prefixed names cannot be agent turn-log directories.
pub const STORE_ID: &str = ".store-id";

/// The legacy device number can change across a reboot or remount. A nonce
/// separates independent stores; the inode also rejects a copied common dir
/// carrying the same nonce. An inode-preserving restore remains indistinguishable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StoreIdentity {
    Legacy([u64; 2]),
    Stable(StableStore),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StableStore {
    #[serde(
        serialize_with = "serialize_uuid",
        deserialize_with = "deserialize_uuid"
    )]
    pub id: Uuid,
    pub inode: u64,
}

fn serialize_uuid<S: serde::Serializer>(id: &Uuid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&id.to_string())
}

fn deserialize_uuid<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
    let text = String::deserialize(deserializer)?;
    Uuid::parse_str(&text).map_err(serde::de::Error::custom)
}

impl StoreIdentity {
    fn inode(self) -> u64 {
        match self {
            Self::Legacy([_, inode]) => inode,
            Self::Stable(store) => store.inode,
        }
    }

    pub fn matches(self, current: Self) -> bool {
        match self {
            Self::Legacy(_) => self.inode() == current.inode(),
            Self::Stable(_) => self == current,
        }
    }
}

/// Watch progress, independent of the agent's lifetime cursor/session state.
/// Keeping it across exec preserves the turn budget and a failed turn's wait
/// for newer mail. `ran` also prevents repeating a first-turn `--fresh`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub ran: u64,
    pub seen: Option<u64>,
    pub check_inbox: bool,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            ran: 0,
            seen: None,
            check_inbox: true,
        }
    }
}

/// Metadata about an admitted turn, never its prompt, reply, or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub id: String,
    /// Agent lifetime turn number, distinct from the watch's `Progress::ran`.
    pub number: u64,
    /// None records an unborn checkout; omission is still corruption.
    #[serde(deserialize_with = "required_nullable")]
    pub start_head: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub session: Option<String>,
    pub mail_ids: Vec<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub cursor: Option<u64>,
}

/// A queue dispatch admission, never a completed model turn or synthetic mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receiver {
    pub attempt_id: String,
    pub session: String,
    pub through: u64,
}

/// A snapshot is safe for non-blocking doctor/status reads. The lock, not a
/// PID in this record, decides whether a writer owns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub schema: String,
    /// Run-store nonce and common-directory inode; legacy records have dev/ino.
    pub store: StoreIdentity,
    pub graph_id: String,
    pub agent: String,
    pub watch_id: String,
    /// Hash of the launcher's effective invocation, excluding its build.
    pub invocation: String,
    pub revision: u64,
    #[serde(deserialize_with = "required_progress")]
    pub progress: Progress,
    #[serde(deserialize_with = "required_nullable")]
    pub current: Option<Turn>,
    #[serde(deserialize_with = "required_nullable")]
    pub current_receiver: Option<Receiver>,
    /// Explicitly resumed turns, retained until a turn consumes their context.
    pub recovery: Vec<Turn>,
    pub receiver_recovery: Vec<Receiver>,
    /// Explicit recovery permits an edited invocation, while an unchanged
    /// invocation must continue the saved budget instead of starting over.
    pub resume_pending: bool,
    /// Latest full archived context. Its record retains any earlier reference.
    /// Store only the hash; paths are derived from it inside the progress folder.
    #[serde(deserialize_with = "required_nullable")]
    pub context_archive: Option<String>,
    pub finished: bool,
}

/// The old record cannot contain a receiver admission. Decode it strictly
/// before adding empty receiver fields; never default a missing v2 admission.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRecord {
    schema: String,
    store: [u64; 2],
    graph_id: String,
    agent: String,
    watch_id: String,
    invocation: String,
    revision: u64,
    #[serde(deserialize_with = "required_progress")]
    progress: Progress,
    #[serde(deserialize_with = "required_nullable")]
    current: Option<Turn>,
    recovery: Vec<Turn>,
    resume_pending: bool,
    #[serde(deserialize_with = "required_nullable")]
    context_archive: Option<String>,
    finished: bool,
}

fn decode(bytes: &[u8]) -> Result<Record, RunError> {
    #[derive(Deserialize)]
    struct Version {
        schema: String,
    }
    let version: Version =
        serde_json::from_slice(bytes).map_err(|_| invalid("corrupt supervisor progress record"))?;
    if version.schema != LEGACY_SCHEMA {
        return serde_json::from_slice(bytes)
            .map_err(|_| invalid("corrupt supervisor progress record"));
    }
    let old: LegacyRecord = serde_json::from_slice(bytes)
        .map_err(|_| invalid("corrupt legacy supervisor progress record"))?;
    debug_assert_eq!(old.schema, LEGACY_SCHEMA);
    Ok(Record {
        schema: PREVIOUS_SCHEMA.into(),
        store: StoreIdentity::Legacy(old.store),
        graph_id: old.graph_id,
        agent: old.agent,
        watch_id: old.watch_id,
        invocation: old.invocation,
        revision: old.revision,
        progress: old.progress,
        current: old.current,
        current_receiver: None,
        recovery: old.recovery,
        receiver_recovery: Vec::new(),
        resume_pending: old.resume_pending,
        context_archive: old.context_archive,
        finished: old.finished,
    })
}

// Missing and explicit null have different meanings in a durable record. In
// particular, an omitted `current` must never authorize a fresh admission.
fn required_nullable<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

fn required_progress<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Progress, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {
        ran: u64,
        #[serde(deserialize_with = "required_nullable")]
        seen: Option<u64>,
        check_inbox: bool,
    }
    let fields = Fields::deserialize(deserializer)?;
    Ok(Progress {
        ran: fields.ran,
        seen: fields.seen,
        check_inbox: fields.check_inbox,
    })
}

pub fn invalid(message: impl Into<String>) -> RunError {
    RunError::failure(CODE, message)
}

fn hex(s: &str, lengths: &[usize]) -> bool {
    lengths.contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

pub fn valid_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|id| !id.is_nil())
}

fn valid_mail_id(id: &str) -> bool {
    // Public message IDs include imported launcher replies (import:<digest>),
    // not only UUIDs. Rooms are contexts, never message IDs. These are IDs of
    // already-admitted messages: credential-shape policy stays at mail ingress.
    !id.is_empty()
        && id.len() <= 128
        && !id
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("room:"))
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub fn check_turn(turn: &Turn) -> Result<(), RunError> {
    if !valid_id(&turn.id)
        || turn.number == 0
        || turn.start_head.as_ref().is_some_and(|head| {
            !hex(head, &[40, 64]) || head.bytes().any(|b| b.is_ascii_uppercase())
        })
        || turn.mail_ids.len() > 1000
        || turn.mail_ids.iter().any(|id| !valid_mail_id(id))
        || turn
            .session
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 4096 || s.chars().any(char::is_control))
    {
        return Err(invalid("invalid interrupted-turn metadata"));
    }
    Ok(())
}

pub fn check_receiver(receiver: &Receiver) -> Result<(), RunError> {
    if !valid_id(&receiver.attempt_id) || !valid_id(&receiver.session) || receiver.through == 0 {
        return Err(invalid("invalid interrupted-receiver metadata"));
    }
    Ok(())
}

impl Record {
    pub fn validate(&self, graph_id: Uuid, agent: &str) -> Result<(), RunError> {
        let version_matches_store = match self.store {
            StoreIdentity::Legacy(_) => self.schema == PREVIOUS_SCHEMA,
            StoreIdentity::Stable(_) => self.schema == SCHEMA,
        };
        if !version_matches_store
            || matches!(self.store, StoreIdentity::Stable(store) if store.id.is_nil())
            || graph_id.is_nil()
            || self.graph_id != graph_id.to_string()
            || self.agent != agent
            || !valid_id(&self.watch_id)
            || !hex(&self.invocation, &[64])
            || self.revision == 0
            || self
                .context_archive
                .as_ref()
                .is_some_and(|hash| !archive_hash(hash))
            || (self.finished && (self.current.is_some() || self.current_receiver.is_some()))
            || (self.current.is_some() && self.current_receiver.is_some())
            || (self.resume_pending && !self.finished)
        {
            return Err(invalid("corrupt or foreign supervisor progress record"));
        }
        crate::state::check_name(&self.agent)?;
        for turn in self.current.iter().chain(&self.recovery) {
            check_turn(turn)?;
        }
        for receiver in self.current_receiver.iter().chain(&self.receiver_recovery) {
            check_receiver(receiver)?;
        }
        Ok(())
    }

    pub fn check_context_archive(&self, path: &Path) -> Result<Option<PathBuf>, RunError> {
        let Some(hash) = &self.context_archive else {
            return Ok(None);
        };
        let archive = archive_path(path, hash);
        self.check_archive_bytes(&archive, hash).map_err(|error| {
            error.with_hint(format!(
                "restore the original recovery archive at {} as a private, owned regular file with one link before continuing; keep the progress record unchanged",
                archive.display()
            ))
        })?;
        Ok(Some(archive))
    }

    fn check_archive_bytes(&self, archive: &Path, hash: &str) -> Result<(), RunError> {
        let bytes =
            read_bytes(archive)?.ok_or_else(|| invalid("recovery context archive is missing"))?;
        if format!("{:x}", Sha256::digest(&bytes)) != hash {
            return Err(invalid("recovery context archive does not match its hash"));
        }
        let old = decode(&bytes).map_err(|_| invalid("corrupt recovery context archive"))?;
        old.validate(
            self.graph_id
                .parse()
                .map_err(|_| invalid("invalid graph identity"))?,
            &self.agent,
        )?;
        Ok(())
    }

    pub fn store_id(&self) -> String {
        store_id(self.store)
    }

    pub fn check_store(&self, current: StoreIdentity) -> Result<(), RunError> {
        if !self.store.matches(current) {
            return Err(invalid(format!(
                "foreign supervisor progress store: recorded {}, current {}",
                self.store_id(), store_id(current)
            ))
            .with_hint(format!(
                "inspect the saved turn and both store identities; to retain the old record and resume explicitly, run {BIN} agents resume {} --store {}",
                self.agent, store_id(current)
            )));
        }
        Ok(())
    }

    pub fn require_ready(&self) -> Result<(), RunError> {
        if let Some(turn) = &self.current {
            return Err(RunError::failure(
                INTERRUPTED,
                format!(
                    "{} has an interrupted turn {}; automatic execution is refused",
                    self.agent, turn.id
                ),
            )
            .with_hint(format!(
                "inspect the turn with {BIN} agents status, then run {BIN} agents resume {}",
                self.agent
            )));
        }
        if let Some(receiver) = &self.current_receiver {
            return Err(RunError::failure(INTERRUPTED, format!(
                "{} has an interrupted receiver dispatch {}; automatic dispatch is refused",
                self.agent, receiver.attempt_id
            )).with_hint(format!(
                "inspect the dispatch with {BIN} agents status, then run {BIN} agents resume {}; the dispatch is charged conservatively and is not resent",
                self.agent
            )));
        }
        Ok(())
    }
}

fn archive_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn archive_path(record: &Path, hash: &str) -> PathBuf {
    // The digest covers the agent and graph as well as its context. Keep the
    // filename bounded even when the encoded agent name is near NAME_MAX.
    record.with_file_name(format!("recovery-{hash}"))
}

pub fn folder(run_dir: &Path, create: bool) -> Result<Option<PathBuf>, RunError> {
    folder_with_sync(run_dir, create, |path| mdkg_format::fs::sync_dir(path))
}

pub fn folder_with_sync(
    run_dir: &Path,
    create: bool,
    mut sync: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<Option<PathBuf>, RunError> {
    let state = run_dir
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "mdkg"));
    let common = state.and_then(Path::parent).filter(|_| {
        run_dir.is_absolute()
            && run_dir.file_name().is_some_and(|n| n == "run")
            && !run_dir.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
    });
    let common =
        common.ok_or_else(|| invalid("progress requires the git common mdkg/run folder"))?;
    let state = common.join("mdkg");
    let path = run_dir.join("progress");
    for (i, p) in [common, state.as_path(), run_dir, path.as_path()]
        .into_iter()
        .enumerate()
    {
        let metadata = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && i > 0 => {
                if !create {
                    return Ok(None);
                }
                // Progress is the first writer for a receiver without saved
                // launcher state. Create each private parent only after the
                // existing parent has passed the ownership/topology checks.
                match fs::DirBuilder::new().mode(0o700).create(p) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(e) => return Err(RunError::io("can't create progress folder", e)),
                }
                fs::symlink_metadata(p)
                    .map_err(|e| RunError::io("can't inspect progress folder", e))?
            }
            Err(e) => return Err(RunError::io("can't inspect progress folder", e)),
        };
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o022 != 0
        {
            return Err(invalid(format!(
                "unsafe supervisor progress folder: {}",
                p.display()
            ))
            .with_hint("supervisor progress requires private directories, including Git's common directory; use a private clone instead of a group-writable repository"));
        }
    }
    // A prior creator may have died (or failed its sync) after any mkdir.
    // Seeing these directories does not prove their parent entries are durable.
    if create {
        for parent in [common, state.as_path(), run_dir, path.as_path()] {
            sync(parent).map_err(|e| RunError::io("can't sync the progress folder", e))?;
        }
    }
    Ok(Some(path))
}

pub fn checked_file(file: &File) -> Result<(), RunError> {
    let m = file
        .metadata()
        .map_err(|e| RunError::io("can't inspect progress file", e))?;
    if !m.is_file()
        || m.nlink() != 1
        || m.len() > CAP
        || m.uid() != rustix::process::geteuid().as_raw()
        || m.mode() & 0o022 != 0
    {
        return Err(invalid("unsafe supervisor progress file"));
    }
    Ok(())
}

pub fn flags() -> i32 {
    (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32
}

pub fn physical_identity(run_dir: &Path) -> Result<[u64; 2], RunError> {
    let common = run_dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| invalid("progress requires the git common mdkg/run folder"))?;
    let metadata = fs::symlink_metadata(common)
        .map_err(|e| RunError::io("can't inspect progress store identity", e))?;
    Ok([metadata.dev(), metadata.ino()])
}

pub fn store_identity(run_dir: &Path, create: bool) -> Result<StoreIdentity, RunError> {
    let physical = physical_identity(run_dir)?;
    let id = if create {
        Some(ensure_store_id(run_dir)?)
    } else {
        read_store_id(run_dir)?
    };
    Ok(match id {
        Some(id) => StoreIdentity::Stable(StableStore {
            id,
            inode: physical[1],
        }),
        None => StoreIdentity::Legacy(physical),
    })
}

pub fn store_id(store: StoreIdentity) -> String {
    match store {
        StoreIdentity::Legacy([device, inode]) => format!("{device:016x}:{inode:016x}"),
        StoreIdentity::Stable(store) => format!("{}:{:016x}", store.id, store.inode),
    }
}

pub fn read_store_id(run_dir: &Path) -> Result<Option<Uuid>, RunError> {
    let Some(bytes) = read_bytes(&run_dir.join(STORE_ID))? else {
        return Ok(None);
    };
    let id = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .and_then(|text| Uuid::parse_str(text).ok())
        .filter(|id| !id.is_nil())
        .ok_or_else(|| invalid("invalid supervisor progress store identity"))?;
    Ok(Some(id))
}

fn ensure_store_id(run_dir: &Path) -> Result<Uuid, RunError> {
    if read_store_id(run_dir)?.is_none() {
        let temporary = run_dir.join(format!(".store-id.{}.tmp", Uuid::now_v7()));
        let publish = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(flags())
                .open(&temporary)?;
            writeln!(file, "{}", Uuid::now_v7())?;
            file.sync_all()?;
            // Other agents initialize the same store under different locks.
            // Readers must see a complete nonce, and the first publisher wins.
            match rustix::fs::renameat_with(
                rustix::fs::CWD,
                &temporary,
                rustix::fs::CWD,
                run_dir.join(STORE_ID),
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => Ok(()),
                Err(error) => Err(error.into()),
            }
        })();
        let _ = fs::remove_file(&temporary);
        publish.map_err(|e| RunError::io("can't publish progress store identity", e))?;
    }
    let id = read_store_id(run_dir)?
        .ok_or_else(|| invalid("supervisor progress store identity disappeared"))?;
    // Also heal an earlier publisher's failed directory barrier before any
    // record is durably bound to this nonce.
    sync_saved(&run_dir.join(STORE_ID), |_| Ok(()))
        .map_err(|e| RunError::io("can't sync progress store identity", e))?;
    Ok(id)
}

pub fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, RunError> {
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags())
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RunError::io("can't read supervisor progress", e)),
    };
    checked_file(&file)?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(CAP + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| RunError::io("can't read supervisor progress", e))?;
    if bytes.len() as u64 > CAP {
        return Err(invalid("supervisor progress exceeds its size limit"));
    }
    Ok(Some(bytes))
}

fn read_record(path: &Path, graph_id: Uuid, agent: &str) -> Result<Option<Record>, RunError> {
    let Some(bytes) = read_bytes(path)? else {
        return Ok(None);
    };
    let record = decode(&bytes)
        .map_err(|_| invalid("corrupt supervisor progress JSON; preserved for inspection"))?;
    record.validate(graph_id, agent)?;
    Ok(Some(record))
}

pub fn read(path: &Path, graph_id: Uuid, agent: &str) -> Result<Option<Record>, RunError> {
    let record = read_record(path, graph_id, agent)?;
    if let Some(record) = &record {
        record.check_context_archive(path)?;
    }
    Ok(record)
}

/// Non-mutating and non-blocking, including when another process owns the watch.
pub fn inspect(run_dir: &Path, graph_id: Uuid, agent: &str) -> Result<Option<Record>, RunError> {
    let Some(view) = inspect_recovery(run_dir, graph_id, agent)? else {
        return Ok(None);
    };
    view.record.check_store(view.store)?;
    if let Some(error) = view.archive_problem {
        return Err(error);
    }
    Ok(Some(view.record))
}

/// Display-only inspection may expose a foreign store's metadata, but never
/// authorizes its use. Archive damage is reported beside the saved metadata;
/// corrupt or unrelated graph/agent records still refuse.
#[derive(Debug)]
pub struct RecoveryView {
    pub record: Record,
    store: StoreIdentity,
    /// Expected path for display, even when missing or damaged. Check
    /// `archive_problem` before using it; execution uses mdkg-run's
    /// `Locked::context_archive_path`.
    pub context_archive: Option<PathBuf>,
    pub archive_problem: Option<RunError>,
}

impl RecoveryView {
    pub fn current_store_id(&self) -> String {
        store_id(self.store)
    }

    pub fn require_current_store(&self) -> Result<(), RunError> {
        self.record.check_store(self.store)
    }
}

pub fn inspect_recovery(
    run_dir: &Path,
    graph_id: Uuid,
    agent: &str,
) -> Result<Option<RecoveryView>, RunError> {
    crate::state::check_name(agent)?;
    let Some(folder) = folder(run_dir, false)? else {
        return Ok(None);
    };
    let path = folder.join(format!("{}.json", crate::state::file_name(agent)));
    let Some(record) = read_record(&path, graph_id, agent)? else {
        return Ok(None);
    };
    Ok(Some(RecoveryView {
        context_archive: record
            .context_archive
            .as_ref()
            .map(|hash| archive_path(&path, hash)),
        archive_problem: record.check_context_archive(&path).err(),
        record,
        store: store_identity(run_dir, false)?,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStep {
    Written,
    Synced,
    Renamed,
    DirectorySynced,
}

pub fn sync_saved(
    path: &Path,
    mut at: impl FnMut(WriteStep) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags())
        .open(path)?;
    file.sync_all()?;
    at(WriteStep::Synced)?;
    mdkg_format::fs::sync_dir(path.parent().expect("progress directory"))?;
    at(WriteStep::DirectorySynced)
}
