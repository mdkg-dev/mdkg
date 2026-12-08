//! API event views. Reading appends no record and makes no event: a reader
//! writes nothing, except one opened with [`Checkpoints::save`], which
//! also saves its replay state (a cache) as it passes each save point.
//! A follower holds no database handle between
//! polls, so a restore can proceed and the next poll checks the new history.
//! Imported log spans are never resolved against the local journal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mdkg_coord::{Command, Coordinator, Lease, Outcome, Status, WorkStatus};
use mdkg_format::event_type as kind;
use mdkg_format::time::rfc3339_ms;
use mdkg_log::record::Record;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{StoreError, log, mail, store};

mod subjects;
use subjects::{message_subjects, review_agents};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub(crate) store: String,
    pub(crate) generation: u64,
    pub(crate) seq: u64,
    pub(crate) hash: String,
}

impl Cursor {
    pub fn encode(&self) -> String {
        format!(
            "c1.{}.{}.{}.{}",
            self.store, self.generation, self.seq, self.hash
        )
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let parts: Vec<_> = text.split('.').collect();
        let ["c1", store, generation, seq, hash] = parts.as_slice() else {
            return None;
        };
        let hex = |s: &str, n| {
            s.len() == n
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let number = |s: &str| {
            (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .then(|| s.parse::<u64>().ok())
                .flatten()
        };
        if !hex(store, 32) || !hex(hash, 16) {
            return None;
        }
        let seq = number(seq)?;
        if seq == 0 || seq > i64::MAX as u64 {
            return None;
        }
        Some(Self {
            store: (*store).into(),
            generation: number(generation)?,
            seq,
            hash: (*hash).into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorProblem {
    Bad,
    Reset,
    Foreign,
    Expired,
}

#[derive(Debug)]
pub enum ReadError {
    Cursor {
        problem: CursorProblem,
        head: String,
    },
    Store(StoreError),
}

impl From<StoreError> for ReadError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}
impl From<rusqlite::Error> for ReadError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Store(value.into())
    }
}
impl From<serde_json::Error> for ReadError {
    fn from(value: serde_json::Error) -> Self {
        Self::Store(value.into())
    }
}

pub(crate) fn invalid(why: &str) -> StoreError {
    StoreError::Log(format!("event view: {why}"))
}

pub(crate) fn short_hash(hash: &str) -> Result<String, StoreError> {
    if !mdkg_log::record::valid_hash(hash) {
        return Err(invalid("invalid record hash"));
    }
    Ok(hash[7..23].into())
}

/// Call only inside the same transaction as the resource read it accompanies.
pub(crate) fn head_in(conn: &Connection) -> Result<Cursor, StoreError> {
    store::check_schema(conn)?;
    let store: String =
        conn.query_row("SELECT value FROM meta WHERE key = 'store_id'", [], |r| {
            r.get(0)
        })?;
    if store.len() != 32
        || !store
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(StoreError::BadMeta("store_id".into()));
    }
    let head = log::head(conn)?;
    if head != log::noted_head(conn)? {
        return Err(invalid("inconsistent log head"));
    }
    let (seq, hash) = head.ok_or_else(|| invalid("empty record chain"))?;
    Ok(Cursor {
        store,
        generation: store::restore_generation(conn)?,
        seq,
        hash: short_hash(&hash)?,
    })
}

pub(crate) fn check_cursor(
    conn: &Connection,
    cursor: &Cursor,
    head: &Cursor,
) -> Result<(), ReadError> {
    let problem = if cursor.store != head.store {
        Some(CursorProblem::Foreign)
    } else if cursor.generation != head.generation || cursor.seq > head.seq {
        Some(CursorProblem::Reset)
    } else {
        let hash: Option<String> = conn
            .query_row(
                "SELECT hash FROM log WHERE seq = ?1",
                [cursor.seq as i64],
                |r| r.get(0),
            )
            .optional()?;
        match hash {
            Some(hash) if short_hash(&hash)? == cursor.hash => None,
            _ => Some(CursorProblem::Reset),
        }
    };
    match problem {
        Some(problem) => Err(ReadError::Cursor {
            problem,
            head: head.encode(),
        }),
        None => Ok(()),
    }
}

/// A canonical RFC 3986 path segment. Encode bytes, so non-ASCII ids also
/// have exactly one spelling; hex digits in escapes are uppercase.
pub fn path(collection: &str, id: &str) -> String {
    format!("/v1/{collection}/{}", segment(id))
}

fn segment(id: &str) -> String {
    let mut out = String::new();
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(out, "%{byte:02X}").expect("writing a string");
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Event {
    pub schema: &'static str,
    pub id: String,
    pub cursor: String,
    pub kind: String,
    pub time: String,
    pub actor: String,
    pub subjects: Vec<String>,
    pub durable: bool,
    pub data: Value,
}

impl Event {
    pub fn value(&self) -> Value {
        json!({"schema":self.schema,"id":self.id,"cursor":self.cursor,"type":self.kind,
            "time":self.time,"actor":self.actor,"subjects":self.subjects,
            "durable":self.durable,"data":self.data})
    }
}

#[derive(Debug)]
pub struct Page {
    pub events: Vec<Event>,
    pub head: String,
    pub more: bool,
}

#[derive(Debug, Clone)]
struct Replay {
    graph: String,
    nodes: BTreeMap<String, String>,
    coordinator: Coordinator,
    journal: i64,
    imported_through: u64,
    channels: BTreeMap<String, Channel>,
    /// The journal from before the log (up to genesis's `journal_seq`)
    /// didn't replay to its recorded outcomes, from this entry on, so the
    /// state it left can't be trusted: coordinator records stay plain
    /// record events, marked `opaque`.
    opaque: Option<i64>,
    /// The coordinator's events from the last journal entry replayed: a
    /// lease event's `requester`, `holder` and `wait_ms` come from them.
    emitted: Vec<mdkg_coord::Event>,
}

/// How [`Replay::apply_to`] treats an outcome today's coordinator doesn't
/// reproduce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Span {
    /// Records name these entries: any divergence is an error.
    Chained,
    /// Entries from before the log, written by older builds. One that
    /// differs only in the order of a list (0.7 ordered scopes by their
    /// lowercase form, so an old `observe_main` lists its leaves in
    /// another order) still replays; any other difference makes the
    /// coordinator's history opaque.
    PreChain,
}

#[derive(Debug, Clone)]
struct Channel {
    by: String,
    created_ms: u64,
    members: BTreeSet<String>,
    last_seq: u64,
}

/// A transient read transaction for every poll, with replay state retained
/// outside SQLite. No records, schema upgrades, purges or mark-shown
/// effects; a reader opened with [`Checkpoints::save`] writes only saved
/// replay states. A clone stages a read that may yet be discarded (K8).
#[derive(Debug, Clone)]
pub struct Reader {
    path: PathBuf,
    position: Option<Cursor>,
    // Cursors publish a short anchor; internal chain links use the full hash.
    full_hash: Option<String>,
    origin: Cursor,
    replay: Replay,
    checkpoints: Checkpoints,
    /// The records [`Reader::open`] replayed to reach its position.
    replayed: u64,
    /// Why the last save of replay states failed, until taken.
    save_failure: Option<String>,
    /// The record of the saved state this reader started from, until a
    /// replay from it fails and the reader replays from the start instead.
    from_save: Option<u64>,
    /// Why a saved state was passed over for a replay from further back,
    /// until taken.
    passed_over: Option<String>,
}

/// The replay state is saved every this many records, so a reader opening
/// at a cursor replays at most this many records after the nearest save.
pub const CHECKPOINT_EVERY: u64 = 1000;

/// The saves kept per build; older ones are dropped as new ones are made.
const CHECKPOINTS_KEPT: i64 = 8;

/// The replay state's format. A saved state is keyed by this format
/// alone, so any build of the same format reads the states another made:
/// a new build resumes from the last save, not from the start. Format 1
/// keyed states by the build's commit too, so every new build replayed
/// the whole log once. Format 3 replays a lease a session holds (no TTL,
/// never due), which format 2 didn't know.
///
/// Bump it whenever a replay could differ: what a state holds, how it is
/// written or read, or how a record changes it (here or in the
/// coordinator it holds). Then a build reads only states of its own
/// format, and passes over the others with a reason
/// ([`Reader::take_passed_over`]). The test
/// `the_replay_format_pins_what_a_saved_state_holds` fails on any such
/// change until the format and its pinned digest move together.
const REPLAY_FORMAT: u32 = 3;

/// Saved replay states, keyed by build and record. A cache: losing it costs
/// only a longer replay. Made by the first reader that saves one, with no
/// schema change.
const CHECKPOINT_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS event_checkpoints (
    version TEXT NOT NULL,
    seq INTEGER NOT NULL,
    hash TEXT NOT NULL,
    replay TEXT NOT NULL,
    PRIMARY KEY (version, seq)
) WITHOUT ROWID;
";

/// Whether a [`Reader`] starts from a saved replay state, and whether it
/// saves its own as it passes each [`CHECKPOINT_EVERY`]th record, for later
/// readers to start from. Saved states are keyed by [`REPLAY_FORMAT`]: a
/// reader uses those of its own format, whichever build saved them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoints {
    /// The saves' key, [`Checkpoints::key`]; None reads and saves none.
    version: Option<String>,
    save: bool,
    every: u64,
}

impl Checkpoints {
    /// Neither reads nor saves states: a replay from the start.
    pub const fn none() -> Self {
        Self {
            version: None,
            save: false,
            every: CHECKPOINT_EVERY,
        }
    }

    /// Reads the states saved in this format and writes nothing: the
    /// store stays byte-identical.
    pub fn read() -> Self {
        Self {
            version: Some(Self::key()),
            ..Self::none()
        }
    }

    /// Also saves states, all those due in one short write transaction
    /// after each read.
    pub fn save() -> Self {
        Self {
            save: true,
            ..Self::read()
        }
    }

    /// The key this format's states are saved under.
    fn key() -> String {
        format!("format-{REPLAY_FORMAT}")
    }

    /// Whether the state after record `seq` is one to save.
    fn due(&self, seq: u64) -> bool {
        self.save && seq.is_multiple_of(self.every)
    }

    /// Saves every `every` records instead (at least 1).
    pub fn every(self, every: u64) -> Self {
        Self {
            every: if every == 0 { 1 } else { every },
            ..self
        }
    }
}

/// A replay state to save: after record `seq`, whose full hash is `hash`.
struct Snapshot {
    seq: u64,
    hash: String,
    replay: String,
    /// Whether it replaces a state saved at `seq` that a replay found bad.
    /// Every other save keeps a state already saved there: a reader that
    /// started from a wrong but readable state must not overwrite a good
    /// one.
    replace: bool,
}

fn read_only(path: &Path) -> Result<Connection, StoreError> {
    store::Store::open_read_only_connection(path)?.ok_or(StoreError::ReadAbsent)
}

/// A read-only head query for consumers which already own their resource
/// snapshot. For lease/status snapshots, use Store::coordinator_with_cursor.
pub fn head(path: &Path) -> Result<String, StoreError> {
    let conn = read_only(path)?;
    let tx = conn.unchecked_transaction()?;
    let head = head_in(&tx)?.encode();
    tx.finish()?;
    Ok(head)
}

impl Reader {
    /// None follows new records; `start` replays all history. Every other
    /// value must be an opaque cursor previously returned by this store.
    /// Uses and saves no replay state ([`Checkpoints::none`]).
    pub fn open(path: &Path, graph: &str, after: Option<&str>) -> Result<Self, ReadError> {
        Self::open_with(path, graph, after, Checkpoints::none())
    }

    /// [`Reader::open`], starting from the newest state this build saved
    /// at or before the cursor, so only the records after it are replayed,
    /// never the whole history before the cursor. With
    /// [`Checkpoints::save`] it saves states as it passes them. A saved
    /// state that doesn't parse, or whose replay fails, is passed over: the
    /// reader replays from the start instead, and a saving reader saves a
    /// good state in its place.
    pub fn open_with(
        path: &Path,
        graph: &str,
        after: Option<&str>,
        checkpoints: Checkpoints,
    ) -> Result<Self, ReadError> {
        Self::open_on(&read_only(path)?, path, graph, after, checkpoints)
    }

    /// [`Reader::open_with`] through `conn`, a read-only connection to the
    /// store at `path` its caller opened (an idle look's, K8).
    pub fn open_on(
        conn: &Connection,
        path: &Path,
        graph: &str,
        after: Option<&str>,
        checkpoints: Checkpoints,
    ) -> Result<Self, ReadError> {
        let tx = conn.unchecked_transaction()?;
        let head = head_in(&tx)?;
        let target = match after {
            Some("start") => None,
            None => Some(head.clone()),
            Some(text) => {
                let cursor = Cursor::parse(text).ok_or_else(|| ReadError::Cursor {
                    problem: CursorProblem::Bad,
                    head: head.encode(),
                })?;
                check_cursor(&tx, &cursor, &head)?;
                Some(cursor)
            }
        };
        let fresh = Replay::new(graph, ttl_in(&tx)?);
        let mut reader = Self {
            path: path.into(),
            position: None,
            full_hash: None,
            origin: head.clone(),
            replay: fresh.clone(),
            checkpoints,
            replayed: 0,
            save_failure: None,
            from_save: None,
            passed_over: None,
        };
        let mut saves = Vec::new();
        if let Some(target) = &target {
            let saved = match &reader.checkpoints.version {
                Some(version) => checkpoint_at(&tx, version, target.seq)?,
                None => None,
            };
            // A saved state that doesn't parse or doesn't replay is passed
            // over once, for a replay from the start that saves a good
            // state at its record.
            let mut redo = None;
            if let Some((seq, hash, text)) = saved {
                match Replay::from_json(graph, &text) {
                    Some(replay) => {
                        reader.position = Some(Cursor {
                            seq,
                            hash: short_hash(&hash)?,
                            ..head.clone()
                        });
                        reader.full_hash = Some(hash);
                        reader.replay = replay;
                        match reader.replay_to(&tx, &head, target, None, &mut saves) {
                            Ok(()) => reader.from_save = Some(seq),
                            Err(e) => {
                                reader.passed_over = Some(format!(
                                    "the state saved at record {seq} didn't replay ({e})"
                                ));
                                redo = Some(seq);
                            }
                        }
                    }
                    None => {
                        reader.passed_over =
                            Some(format!("the state saved at record {seq} didn't parse"));
                        redo = Some(seq);
                    }
                }
                if redo.is_some() {
                    reader.position = None;
                    reader.full_hash = None;
                    reader.replay = fresh;
                    reader.replayed = 0;
                    saves.clear();
                    reader.replay_to(&tx, &head, target, redo, &mut saves)?;
                }
            } else {
                if let Some(version) = &reader.checkpoints.version {
                    reader.passed_over = other_format(&tx, version, target.seq)?;
                }
                reader.replay_to(&tx, &head, target, None, &mut saves)?;
            }
        }
        tx.finish()?;
        reader.save(saves);
        Ok(reader)
    }

    /// Replays from the reader's position to `target`, queueing the states
    /// due for saving: the newest ones only, since only those are kept,
    /// and the state after `redo` (a saved state to replace).
    fn replay_to(
        &mut self,
        tx: &Connection,
        head: &Cursor,
        target: &Cursor,
        redo: Option<u64>,
        saves: &mut Vec<Snapshot>,
    ) -> Result<(), StoreError> {
        let from = self.position.as_ref().map_or(0, |c| c.seq);
        let keep_from = target
            .seq
            .saturating_sub(self.checkpoints.every * CHECKPOINTS_KEPT as u64);
        let mut stmt = tx.prepare(
            "SELECT seq, hash, record FROM log WHERE seq > ?1 AND seq <= ?2 ORDER BY seq",
        )?;
        let mut rows = stmt.query(params![from as i64, target.seq as i64])?;
        while let Some(row) = rows.next()? {
            let (record, hash) =
                read_record(row, self.position.as_ref(), self.full_hash.as_deref())?;
            self.replay.event(tx, &record, &hash, head)?;
            self.replayed += 1;
            let replacing = redo == Some(record.seq);
            if record.seq > keep_from || replacing {
                self.snapshot(record.seq, &hash, saves, replacing)?;
            }
            self.position = Some(Cursor {
                seq: record.seq,
                hash: short_hash(&hash)?,
                ..head.clone()
            });
            self.full_hash = Some(hash);
        }
        if self.position.as_ref() != Some(target) {
            return Err(invalid("history missing before cursor"));
        }
        Ok(())
    }

    /// The records [`Reader::open_with`] replayed to reach its position:
    /// those after the saved state it started from, or the whole history
    /// before the cursor when none was usable.
    pub fn replayed(&self) -> u64 {
        self.replayed
    }

    /// Queues the replay state after record `seq` for saving, when saving
    /// and `seq` is a save point, or `replacing` a state saved there.
    fn snapshot(
        &self,
        seq: u64,
        hash: &str,
        saves: &mut Vec<Snapshot>,
        replacing: bool,
    ) -> Result<(), StoreError> {
        if self.checkpoints.due(seq) || (replacing && self.checkpoints.save) {
            saves.push(Snapshot {
                seq,
                hash: hash.to_owned(),
                replay: self.replay.to_json()?,
                replace: replacing,
            });
        }
        Ok(())
    }

    /// Saves `saves` in one short write transaction of its own. A cache
    /// write: it appends no record and makes no event, and any failure (a
    /// busy writer, a newer schema) leaves the store as it was and the read
    /// goes on; [`Reader::take_save_failure`] says why.
    fn save(&mut self, saves: Vec<Snapshot>) {
        if saves.is_empty() {
            return;
        }
        let Some(version) = &self.checkpoints.version else {
            return;
        };
        if let Err(e) = save_checkpoints(&self.path, version, &saves) {
            self.save_failure = Some(e.to_string());
        }
    }

    /// Why the last save of replay states failed, once: the caller logs it.
    pub fn take_save_failure(&mut self) -> Option<String> {
        self.save_failure.take()
    }

    /// Why a saved replay state was passed over for a replay from further
    /// back, once: one in another format, one that didn't parse, or one
    /// that didn't replay. The caller logs it; the read itself is right.
    pub fn take_passed_over(&mut self) -> Option<String> {
        self.passed_over.take()
    }

    pub fn cursor(&self) -> Option<String> {
        self.position.as_ref().map(Cursor::encode)
    }

    /// The events after the reader's position, at most `limit`. When the
    /// reader started from a saved state and this read fails, it replays
    /// from the start to its position once (a saving reader saves a good
    /// state in place of the one it started from) and reads again.
    pub fn poll(&mut self, limit: usize) -> Result<Page, ReadError> {
        self.poll_on(&read_only(&self.path)?, limit)
    }

    /// [`Reader::poll`] through `conn`, a read-only connection to this
    /// reader's store its caller opened (an idle look's, K8).
    pub fn poll_on(&mut self, conn: &Connection, limit: usize) -> Result<Page, ReadError> {
        match self.poll_once(conn, limit) {
            Err(ReadError::Store(e)) if self.from_save.is_some() => {
                let redo = self.from_save.take();
                self.passed_over =
                    redo.map(|seq| format!("the state saved at record {seq} didn't replay ({e})"));
                self.replay_from_start(conn, redo)?;
                self.poll_once(conn, limit)
            }
            result => result,
        }
    }

    /// Replays from the start to the reader's position, queueing the state
    /// after `redo` to replace the saved one there.
    fn replay_from_start(&mut self, conn: &Connection, redo: Option<u64>) -> Result<(), ReadError> {
        let Some(target) = self.position.clone() else {
            return Ok(());
        };
        let tx = conn.unchecked_transaction()?;
        let head = head_in(&tx)?;
        check_cursor(&tx, &target, &head)?;
        self.replay = Replay::new(&self.replay.graph, ttl_in(&tx)?);
        self.position = None;
        self.full_hash = None;
        self.replayed = 0;
        let mut saves = Vec::new();
        self.replay_to(&tx, &head, &target, redo, &mut saves)?;
        tx.finish()?;
        self.save(saves);
        Ok(())
    }

    fn poll_once(&mut self, conn: &Connection, limit: usize) -> Result<Page, ReadError> {
        let tx = conn.unchecked_transaction()?;
        let head = head_in(&tx)?;
        check_cursor(&tx, self.position.as_ref().unwrap_or(&self.origin), &head)?;
        if self.position.as_ref().is_some_and(|c| c.seq == head.seq) {
            tx.finish()?;
            return Ok(Page {
                events: Vec::new(),
                head: head.encode(),
                more: false,
            });
        }
        let mut replay = self.replay.clone();
        let mut position = self.position.clone();
        let mut full_hash = self.full_hash.clone();
        let mut events = Vec::new();
        let mut stmt =
            tx.prepare("SELECT seq, hash, record FROM log WHERE seq > ?1 ORDER BY seq LIMIT ?2")?;
        let mut rows = stmt.query(params![
            position.as_ref().map_or(0, |c| c.seq as i64),
            i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
        ])?;
        let mut saves = Vec::new();
        while let Some(row) = rows.next()? {
            let (record, hash) = read_record(row, position.as_ref(), full_hash.as_deref())?;
            events.push(replay.event(&tx, &record, &hash, &head)?);
            if self.checkpoints.due(record.seq) {
                saves.push(Snapshot {
                    seq: record.seq,
                    hash: hash.clone(),
                    replay: replay.to_json()?,
                    replace: false,
                });
            }
            position = Some(Cursor {
                seq: record.seq,
                hash: short_hash(&hash)?,
                ..head.clone()
            });
            full_hash = Some(hash);
        }
        let more = position.as_ref().is_none_or(|c| c.seq < head.seq);
        drop(rows);
        drop(stmt);
        tx.finish()?;
        self.position = position;
        self.full_hash = full_hash;
        self.replay = replay;
        self.save(saves);
        Ok(Page {
            events,
            head: head.encode(),
            more,
        })
    }
}

/// The newest replay state saved under `version` at or before `seq` that
/// belongs to this history (its hash is the log's at its seq): its seq,
/// full hash and saved text. None when there's none.
fn checkpoint_at(
    conn: &Connection,
    version: &str,
    seq: u64,
) -> Result<Option<(u64, String, String)>, StoreError> {
    let exists = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'event_checkpoints'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        return Ok(None);
    }
    let found: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT c.seq, c.hash, c.replay FROM event_checkpoints AS c \
             JOIN log ON log.seq = c.seq AND log.hash = c.hash \
             WHERE c.version = ?1 AND c.seq <= ?2 ORDER BY c.seq DESC LIMIT 1",
            params![version, seq as i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(found.map(|(seq, hash, text)| (seq as u64, hash, text)))
}

/// Why no state of this format serves a reader at `seq` when one in
/// another format would have: the newest such state's key, or None when
/// there's none (or no saves at all).
fn other_format(conn: &Connection, version: &str, seq: u64) -> Result<Option<String>, StoreError> {
    let exists = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'event_checkpoints'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        return Ok(None);
    }
    let other: Option<String> = conn
        .query_row(
            "SELECT version FROM event_checkpoints WHERE version != ?1 AND seq <= ?2 \
             ORDER BY seq DESC LIMIT 1",
            params![version, seq as i64],
            |r| r.get(0),
        )
        .optional()?;
    Ok(other.map(|key| {
        let format = key
            .strip_prefix("format-")
            .or_else(|| key.rsplit_once('+').map(|(_, f)| f))
            .unwrap_or("unknown");
        format!(
            "the saved states are in replay format {format}, and this build reads format \
             {REPLAY_FORMAT}"
        )
    }))
}

/// Writes `saves` under `version` in one IMMEDIATE transaction, each only
/// where the log still holds its record and replacing any state saved
/// there before (one that failed to replay), then drops this build's saves
/// past the newest [`CHECKPOINTS_KEPT`] and every save from another build
/// that no longer fits among them.
fn save_checkpoints(path: &Path, version: &str, saves: &[Snapshot]) -> Result<(), StoreError> {
    let mut conn = checkpoint_writer(path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    store::check_schema(&tx)?;
    tx.execute_batch(CHECKPOINT_SCHEMA)?;
    for save in saves {
        let insert = if save.replace {
            "INSERT OR REPLACE"
        } else {
            "INSERT OR IGNORE"
        };
        tx.execute(
            &format!(
                "{insert} INTO event_checkpoints (version, seq, hash, replay) \
                 SELECT ?1, seq, hash, ?3 FROM log WHERE seq = ?2 AND hash = ?4"
            ),
            params![version, save.seq as i64, save.replay, save.hash],
        )?;
    }
    tx.execute(
        "DELETE FROM event_checkpoints WHERE seq < (SELECT seq FROM event_checkpoints \
         WHERE version = ?1 ORDER BY seq DESC LIMIT 1 OFFSET ?2)",
        params![version, CHECKPOINTS_KEPT - 1],
    )?;
    tx.commit()?;
    Ok(())
}

/// The connection a save writes on. It writes the store's own file, and
/// its commit may move the WAL's frames into it (a checkpoint), so it
/// takes the store's durable settings (FULL sync and the full barrier),
/// like every other writer. It waits only briefly: a save that can't get
/// the lock is reported and skipped, never awaited.
fn checkpoint_writer(path: &Path) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(200))?;
    store::durable_settings(&conn)?;
    Ok(conn)
}

/// The store's lease time to live, which a replay's coordinator starts with.
fn ttl_in(tx: &Connection) -> Result<u64, StoreError> {
    let ttl: String = tx.query_row("SELECT value FROM meta WHERE key = 'ttl'", [], |r| r.get(0))?;
    ttl.parse().map_err(|_| StoreError::BadMeta("ttl".into()))
}

fn read_record(
    row: &rusqlite::Row<'_>,
    before: Option<&Cursor>,
    previous_hash: Option<&str>,
) -> Result<(Record, String), StoreError> {
    let seq: i64 = row.get(0)?;
    let hash: String = row.get(1)?;
    let text: String = row.get(2)?;
    let (record, sealed) = Record::parse(&text).map_err(|e| StoreError::Log(e.to_string()))?;
    if record.seq != seq as u64 || hash != sealed {
        return Err(invalid("record differs from its index"));
    }
    let expected = before.map_or(1, |c| c.seq + 1);
    if record.seq != expected || record.prev.as_deref() != previous_hash {
        return Err(invalid("gap or broken link in event history"));
    }
    Ok((record, hash))
}

fn read_mail<T>(result: Result<T, mail::MailError>) -> Result<T, StoreError> {
    result.map_err(|e| match e {
        mail::MailError::Store(e) => e,
        _ => invalid("mail record unavailable"),
    })
}

/// A journal entry as replayed: its command and journaled outcome, whether
/// replaying it changed the coordinator, and for a work state, the leaf's
/// state before it.
struct Applied {
    command: Command,
    outcome: Outcome,
    changed: bool,
    work_before: Option<WorkStatus>,
}

impl Replay {
    /// The state before the first record.
    fn new(graph: &str, ttl: u64) -> Self {
        Self {
            graph: graph.into(),
            nodes: BTreeMap::new(),
            coordinator: Coordinator::new(ttl),
            journal: 0,
            imported_through: 0,
            channels: BTreeMap::new(),
            opaque: None,
            emitted: Vec::new(),
        }
    }

    /// The state as a saved checkpoint holds it (all but the graph, which
    /// the reader supplies).
    fn to_json(&self) -> Result<String, StoreError> {
        let channels: serde_json::Map<String, Value> = self
            .channels
            .iter()
            .map(|(name, c)| {
                (
                    name.clone(),
                    json!({
                        "by": c.by,
                        "created_ms": c.created_ms,
                        "members": c.members,
                        "last_seq": c.last_seq,
                    }),
                )
            })
            .collect();
        Ok(serde_json::to_string(&json!({
            "nodes": self.nodes,
            "coordinator": serde_json::to_value(&self.coordinator)?,
            "journal": self.journal,
            "imported_through": self.imported_through,
            "channels": channels,
            "opaque": self.opaque,
            "emitted": serde_json::to_value(&self.emitted)?,
        }))?)
    }

    /// A saved state, for `graph`; None when it doesn't parse (it is then
    /// ignored, and the reader replays from further back).
    fn from_json(graph: &str, text: &str) -> Option<Self> {
        let mut v: Value = serde_json::from_str(text).ok()?;
        let mut take = |key: &str| v.get_mut(key).map(Value::take);
        let nodes = serde_json::from_value(take("nodes")?).ok()?;
        let coordinator = serde_json::from_value(take("coordinator")?).ok()?;
        let journal = take("journal")?.as_i64()?;
        let imported_through = take("imported_through")?.as_u64()?;
        let opaque = serde_json::from_value(take("opaque")?).ok()?;
        let emitted = serde_json::from_value(take("emitted")?).ok()?;
        let mut channels = BTreeMap::new();
        for (name, c) in take("channels")?.as_object()? {
            channels.insert(
                name.clone(),
                Channel {
                    by: c.get("by")?.as_str()?.to_owned(),
                    created_ms: c.get("created_ms")?.as_u64()?,
                    members: serde_json::from_value(c.get("members")?.clone()).ok()?,
                    last_seq: c.get("last_seq")?.as_u64()?,
                },
            );
        }
        Some(Self {
            graph: graph.to_owned(),
            nodes,
            coordinator,
            journal,
            imported_through,
            channels,
            opaque,
            emitted,
        })
    }

    /// Replays the journal up to `target`; the last entry replayed. Once
    /// the history is opaque, entries are read and checked for gaps but not
    /// applied, so none changes the state and no coordination event is
    /// derived.
    fn apply_to(
        &mut self,
        conn: &Connection,
        target: i64,
        span: Span,
    ) -> Result<Option<Applied>, StoreError> {
        if target < self.journal {
            return Err(invalid("journal position moved backwards"));
        }
        let mut stmt = conn.prepare(
            "SELECT seq, command, outcome FROM journal WHERE seq > ?1 AND seq <= ?2 ORDER BY seq",
        )?;
        let mut rows = stmt.query(params![self.journal, target])?;
        let mut last = None;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            if seq != self.journal + 1 {
                return Err(invalid("journal gap"));
            }
            let command: Command = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let outcome: Outcome = serde_json::from_str(&row.get::<_, String>(2)?)?;
            let work_before = match &command {
                Command::SetWork { leaf, .. } => self.coordinator.work(leaf).cloned(),
                _ => None,
            };
            self.emitted.clear();
            if self.opaque.is_some() {
                self.journal = seq;
                last = Some(Applied {
                    command,
                    outcome,
                    changed: false,
                    work_before,
                });
                continue;
            }
            // Whether the state changed, without a copy of it from before:
            // a copy per entry was most of a long replay's time.
            let (replayed, changed) = self.coordinator.apply_changed(&command);
            self.emitted = self.coordinator.drain_events();
            if replayed != outcome {
                match span {
                    Span::Chained => return Err(StoreError::ReplayDiverged(seq)),
                    Span::PreChain if same_but_order(replayed, outcome.clone()) => {}
                    Span::PreChain => {
                        self.opaque = Some(seq);
                        self.nodes.clear();
                        self.journal = seq;
                        last = Some(Applied {
                            command,
                            outcome,
                            changed,
                            work_before,
                        });
                        continue;
                    }
                }
            }
            // An idempotent claim can return an older effective lease even
            // when the attempted node differs. Reconciliation can also clear
            // an old node association, so both paths use effective metadata.
            let effective = match (&command, &outcome) {
                (Command::Claim { .. }, Outcome::Lease { lease })
                | (
                    Command::Reconcile { .. },
                    Outcome::Reconciled {
                        lease,
                        status: Status::Active,
                    },
                ) => self.coordinator.lease(lease),
                _ => None,
            };
            if let Some(lease) = effective.filter(|l| l.status == Status::Active) {
                if let Some(node) = &lease.node {
                    self.nodes.insert(lease.scope.to_string(), node.clone());
                } else {
                    self.nodes.remove(lease.scope.as_str());
                }
            }
            self.journal = seq;
            last = Some(Applied {
                command,
                outcome,
                changed,
                work_before,
            });
        }
        if self.journal != target {
            return Err(invalid("missing journal entry"));
        }
        Ok(last)
    }

    fn event(
        &mut self,
        conn: &Connection,
        record: &Record,
        hash: &str,
        head: &Cursor,
    ) -> Result<Event, StoreError> {
        let mut event = Event {
            schema: "mdkg.api.event.v1",
            id: hash.into(),
            cursor: Cursor {
                seq: record.seq,
                hash: short_hash(hash)?,
                ..head.clone()
            }
            .encode(),
            kind: kind::RECORD_APPENDED.into(),
            time: record.ts.clone(),
            actor: record.actor.clone(),
            subjects: vec![path("records", &record.seq.to_string())],
            durable: true,
            data: json!({"kind": record.kind, "record": record}),
        };
        if record.seq <= self.imported_through || record.kind.starts_with("legacy.") {
            event.data["imported"] = true.into();
            return Ok(event);
        }
        if record.kind == "log.import" {
            let count = record
                .body
                .get("count")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("import count missing"))?;
            self.imported_through = record
                .seq
                .checked_add(count)
                .ok_or_else(|| invalid("import span overflow"))?;
            if self.imported_through > head.seq {
                return Err(invalid("incomplete imported span"));
            }
            return Ok(event);
        }
        if record.kind == "log.genesis" {
            let journal = record
                .body
                .get("journal_seq")
                .and_then(Value::as_i64)
                .ok_or_else(|| invalid("genesis journal position missing"))?;
            // The journal the store had before its log began. A span that
            // doesn't replay says so here, once, and where it stopped.
            self.apply_to(conn, journal, Span::PreChain)?;
            if let Some(seq) = self.opaque {
                event.data["opaque"] = true.into();
                event.data["diverged_at"] = seq.into();
            }
            return Ok(event);
        }
        // Native fallback records still name the resources a client should
        // re-read, including a refused commit which ended its lease. Foreign
        // imported subjects above never acquire local resource identities.
        for subject in &record.subject {
            let resource = if let Some(id) = subject.strip_prefix("lease:") {
                Some(path("leases", id))
            } else if let Some(id) = subject.strip_prefix("changeset:") {
                Some(path("changesets", id))
            } else if let Some(id) = subject.strip_prefix("msg:") {
                Some(path("messages", id))
            } else if let Some(id) = subject.strip_prefix("room:") {
                Some(path("channels", id))
            } else if subject.starts_with("store:") {
                Some("/v1".into())
            } else {
                self.node_path_of_key(subject)
            };
            if let Some(resource) = resource {
                event.subjects.push(resource);
            }
        }
        event.subjects.sort();
        event.subjects.dedup();
        if log::COORDINATOR_KINDS.contains(&record.kind.as_str()) {
            let journal = record
                .body
                .get("journal")
                .and_then(Value::as_i64)
                .ok_or_else(|| invalid("record journal position missing"))?;
            if journal <= self.journal {
                return Err(invalid("duplicate local journal reference"));
            }
            let Applied {
                command,
                outcome,
                changed,
                work_before,
            } = self
                .apply_to(conn, journal, Span::Chained)?
                .ok_or_else(|| invalid("record journal entry missing"))?;
            if record.body.get("command") != Some(&serde_json::to_value(&command)?)
                || record.body.get("outcome") != Some(&serde_json::to_value(&outcome)?)
            {
                return Err(invalid("record and journal disagree"));
            }
            event.data["refused"] = outcome.error().is_some().into();
            if let Some(error) = outcome.error() {
                event.data["code"] = refusal_code(error).into();
            }
            if self.opaque.is_some() {
                event.data["opaque"] = true.into();
            }
            // A claim changes the state only when it records a new lease, so
            // a refused one that did was refused just now, not repeated.
            let refused_claim = matches!((&command,&outcome),(Command::Claim{..},Outcome::Refused{error:mdkg_coord::Error::Held(id)}) if changed && self.coordinator.lease(id).is_some_and(|l|l.status==Status::Conflict));
            if (outcome.error().is_none() || refused_claim) && changed {
                self.coordination_event(&mut event, &command, &outcome, work_before.as_ref())?;
            }
            return Ok(event);
        }
        match record.kind.as_str() {
            // The ledger's records: the node is the subject, and the data is
            // the entry as of the record (its snapshot) or the settle record
            // itself. A node id that's missing or doesn't parse leaves the
            // plain record event, never a failed read.
            "entry.open" | "entry.change" | "ledger.settle" => {
                let node = record.body.get("node").and_then(Value::as_str);
                if let Some(subject) = node.and_then(|n| self.node_path_of_key(n)) {
                    event.kind = match record.kind.as_str() {
                        "entry.open" => kind::ENTRY_OPENED,
                        "entry.change" => kind::ENTRY_CHANGED,
                        _ => kind::LEDGER_SETTLED,
                    }
                    .into();
                    event.subjects = vec![subject.clone()];
                    event.subjects.extend(review_agents(conn, &record.body)?);
                    if record.kind != "ledger.settle" {
                        let actor = path("agents", &record.actor);
                        if !event.subjects.contains(&actor) {
                            event.subjects.push(actor);
                        }
                    }
                    event.data = json!({"node": subject, "record": record.body});
                }
            }
            "msg.send" => {
                store::check_mail_schema(conn)?;
                let id = body_str(record, "message_id")?;
                // v1 retains message headers and recipient rows permanently;
                // retention removes only msg_bodies. A missing header is store
                // damage, so stop rather than fabricate a historical message.
                let mut message = read_mail(mail::message_by_id(conn, id))?
                    .ok_or_else(|| invalid("sent message missing"))?;
                // The recipient set is immutable. Only body presence comes from
                // today's row; acknowledgments happened after this event.
                for delivery in &mut message.deliveries {
                    delivery.state = "delivered".into();
                    delivery.acked_by = None;
                    delivery.acked_via = None;
                    delivery.acked_ms = None;
                    delivery.outcome = None;
                }
                if let Some(channel) = &message.room
                    && let Some(state) = self.channels.get_mut(channel)
                {
                    state.last_seq = message.seq;
                }
                event.kind = kind::MESSAGE_SENT.into();
                event.subjects = message_subjects(&message);
                event.data = json!({"message": message_value(&message)});
            }
            "msg.ack" => {
                let mut acked = Vec::new();
                let mut subjects = BTreeSet::new();
                for pair in body_array(record, "acked")? {
                    let id = pair
                        .get("message_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid("ack message missing"))?;
                    let mailbox = pair
                        .get("mailbox")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid("ack mailbox missing"))?;
                    let message = path("messages", id);
                    let mailbox = path("mailboxes", mailbox);
                    subjects.extend([message.clone(), mailbox.clone()]);
                    let mut item = json!({"message":message,"mailbox":mailbox});
                    // The time since send, on records that carry it.
                    if let Some(age) = pair.get("age_ms").and_then(Value::as_u64) {
                        item["age_ms"] = age.into();
                    }
                    acked.push(item);
                }
                let purged = message_paths(body_array(record, "purged")?)?;
                subjects.extend(purged.iter().cloned());
                for pair in body_array(record, "acked")? {
                    if let Some(id) = pair.get("message_id").and_then(Value::as_str)
                        && let Some(message) = read_mail(mail::message_by_id(conn, id))?
                    {
                        subjects.extend(message_subjects(&message));
                    }
                }
                for id in strings(body_array(record, "purged")?)? {
                    if let Some(message) = read_mail(mail::message_by_id(conn, &id))? {
                        subjects.extend(message_subjects(&message));
                    }
                }
                event.kind = kind::MESSAGE_ACKED.into();
                event.subjects = subjects.into_iter().collect();
                event.data = json!({"acked":acked,"by":body_str(record,"by")?,"purged":purged});
            }
            "msg.purge" => {
                let messages = message_paths(body_array(record, "purged")?)?;
                event.kind = kind::MESSAGE_PURGED.into();
                let mut subjects: BTreeSet<String> = messages.iter().cloned().collect();
                for id in strings(body_array(record, "purged")?)? {
                    if let Some(message) = read_mail(mail::message_by_id(conn, &id))? {
                        subjects.extend(message_subjects(&message));
                    }
                }
                event.subjects = subjects.into_iter().collect();
                event.data = json!({"messages":messages,"reason":body_str(record,"reason")?});
            }
            // A record kind whose replay changes the saved state joins the
            // replay format test's STATE_KINDS and its history.
            "room.create" | "room.join" | "room.leave" => {
                let name = body_str(record, "room")?;
                if record.kind == "room.create" {
                    // Immutable metadata is not in old create records. The
                    // original channel row survives all membership changes.
                    store::check_mail_schema(conn)?;
                    let stored = read_mail(mail::room_on(conn, name))?;
                    self.channels.insert(
                        name.into(),
                        Channel {
                            by: stored.created_by,
                            created_ms: stored.created_ms,
                            members: strings(body_array(record, "members")?)?
                                .into_iter()
                                .collect(),
                            last_seq: 0,
                        },
                    );
                } else {
                    let Some(channel) = self.channels.get_mut(name) else {
                        // The channel may predate this store's log. Its current
                        // membership cannot establish a historical baseline.
                        return Ok(event);
                    };
                    if record.kind == "room.join" {
                        channel
                            .members
                            .extend(strings(body_array(record, "added")?)?);
                    } else {
                        for member in strings(body_array(record, "removed")?)? {
                            channel.members.remove(&member);
                        }
                    }
                }
                let channel = self
                    .channels
                    .get(name)
                    .ok_or_else(|| invalid("channel history missing"))?;
                event.kind = match record.kind.as_str() {
                    "room.create" => kind::CHANNEL_CREATED,
                    "room.join" => kind::CHANNEL_JOINED,
                    _ => kind::CHANNEL_LEFT,
                }
                .into();
                event.subjects = vec![path("channels", name)];
                event.data = json!({"channel":{"uri":path("channels",name),"name":name,"createdBy":channel.by,"createdAt":rfc3339_ms(channel.created_ms),"members":channel.members,"defaultContext":format!("room:{name}"),"last_seq":channel.last_seq}});
            }
            // A supervisor's transition: `mdkg.supervisor.<kind>`, about the
            // supervisor and the agent it names, with the transition as the
            // data. One whose kind doesn't read as one stays a plain record.
            crate::lifecycle::KIND => {
                if let Some(kind) = crate::lifecycle::event_kind(&record.body) {
                    let text = |key| record.body.get(key).and_then(Value::as_str);
                    event.kind = crate::lifecycle::stream_event_type(kind);
                    event.subjects = text("supervisor_id")
                        .map(|id| path("supervisors", id))
                        .into_iter()
                        .chain(text("agent").map(|agent| path("agents", agent)))
                        .collect();
                    event.data = Value::Object(record.body.clone());
                }
            }
            // A session's move: `mdkg.session.<state>`, about the session
            // and its task's node, with the record as the data. One whose
            // state doesn't read as one stays a plain record.
            crate::session::TRANSITION => {
                let text = |key| record.body.get(key).and_then(Value::as_str);
                if let (Some(to), Some(id)) = (
                    text("to").and_then(crate::session::State::parse),
                    text("session"),
                ) {
                    event.kind = to.event_type().into();
                    event.subjects = [path("sessions", id), path("agents", &record.actor)]
                        .into_iter()
                        .chain(text("task").and_then(|t| self.node_path_of_key(t)))
                        .collect();
                    event.data = Value::Object(record.body.clone());
                }
            }
            crate::session::BOOT => {
                event.kind = kind::SESSION_BOOT.into();
                event.subjects = vec!["/v1/sessions".into(), path("agents", &record.actor)];
                event.data = Value::Object(record.body.clone());
            }
            // A queue item's move: `mdkg.queue.<state>`, about the item,
            // when its subject is a node that node, and the agents it's
            // for: its addressee (`agent`) and its claimer (`by`), so a
            // watch selects an agent's queue work by its subject. One whose
            // state doesn't read as one stays a plain record.
            crate::queue::TRANSITION => {
                let text = |key| record.body.get(key).and_then(Value::as_str);
                if let (Some(to), Some(id)) = (
                    text("to").and_then(crate::queue::ItemState::parse),
                    text("item"),
                ) {
                    event.kind = to.event_type().into();
                    event.subjects = std::iter::once(path("queue", id))
                        .chain(text("subject").and_then(|t| self.node_path_of_key(t)))
                        .collect();
                    for agent in ["agent", "by"].into_iter().filter_map(text) {
                        let agent = path("agents", agent);
                        if !event.subjects.contains(&agent) {
                            event.subjects.push(agent);
                        }
                    }
                    event.data = Value::Object(record.body.clone());
                }
            }
            _ => {}
        }
        Ok(event)
    }

    fn node_path(&self, leaf: &str) -> Option<String> {
        self.node_path_of_key(self.nodes.get(leaf)?)
    }

    fn node_path_of_key(&self, key: &str) -> Option<String> {
        let id = key.rsplit_once('#').map_or(key, |(_, id)| id);
        mdkg_format::id::NodeId::parse(id).ok()?;
        Some(format!(
            "{}/nodes/{}",
            path("graphs", &self.graph),
            segment(id)
        ))
    }

    /// A refusal's `requester` and `holder`, and a grant's `wait_ms`, from
    /// the coordinator's own events for `lease`.
    fn wait_fields(&self, data: &mut Value, lease: &mdkg_coord::LeaseId) {
        use mdkg_coord::EventKind;
        for e in self.emitted.iter().filter(|e| &e.lease == lease) {
            match e.kind {
                EventKind::Conflict => {
                    if let Some(requester) = &e.requester {
                        data["requester"] = requester.as_str().into();
                    }
                    if let Some(h) = &e.holder {
                        data["holder"] = json!({"owner":h.owner,"lease":h.lease.to_string()});
                    }
                }
                EventKind::Granted => {
                    if let Some(wait) = e.wait_ms {
                        data["wait_ms"] = wait.into();
                    }
                }
                _ => {}
            }
        }
    }

    fn coordination_event(
        &self,
        event: &mut Event,
        command: &Command,
        outcome: &Outcome,
        work_before: Option<&WorkStatus>,
    ) -> Result<(), StoreError> {
        let mut leases = Vec::new();
        let kind = match (command, outcome) {
            (
                Command::Claim { .. },
                Outcome::Refused {
                    error: mdkg_coord::Error::Held(lease),
                },
            )
            | (Command::Claim { .. }, Outcome::Lease { lease }) => {
                let lease = self
                    .coordinator
                    .lease(lease)
                    .ok_or_else(|| invalid("claimed lease missing"))?;
                leases.push(lease);
                if lease.status == Status::Conflict {
                    kind::LEASE_REFUSED
                } else {
                    kind::LEASE_CLAIMED
                }
            }
            (Command::Heartbeat { lease, .. }, Outcome::Deadline { .. }) => {
                leases.push(
                    self.coordinator
                        .lease(lease)
                        .ok_or_else(|| invalid("renewed lease missing"))?,
                );
                kind::LEASE_RENEWED
            }
            (Command::Release { lease, .. }, Outcome::Done) => {
                leases.push(
                    self.coordinator
                        .lease(lease)
                        .ok_or_else(|| invalid("released lease missing"))?,
                );
                kind::LEASE_RELEASED
            }
            (Command::Hold { lease, .. }, Outcome::Done) => {
                leases.push(
                    self.coordinator
                        .lease(lease)
                        .ok_or_else(|| invalid("held lease missing"))?,
                );
                kind::LEASE_HELD_BY_SESSION
            }
            (Command::Expire { lease, .. }, Outcome::Done) => {
                leases.push(
                    self.coordinator
                        .lease(lease)
                        .ok_or_else(|| invalid("expired lease missing"))?,
                );
                kind::LEASE_EXPIRED
            }
            (Command::ExpireDue { .. }, Outcome::Expired { leases: ids }) => {
                for id in ids {
                    leases.push(
                        self.coordinator
                            .lease(id)
                            .ok_or_else(|| invalid("expired lease missing"))?,
                    );
                }
                kind::LEASE_EXPIRED
            }
            (Command::Reconcile { .. }, Outcome::Reconciled { lease, .. }) => {
                leases.push(
                    self.coordinator
                        .lease(lease)
                        .ok_or_else(|| invalid("reconciled lease missing"))?,
                );
                kind::LEASE_RECONCILED
            }
            _ => "",
        };
        if !leases.is_empty() {
            event.kind = kind.into();
            event.subjects = leases
                .iter()
                .map(|l| path("leases", &l.id.to_string()))
                .collect();
            event.subjects.push(path("agents", &event.actor));
            for lease in &leases {
                event.subjects.push(path("agents", lease.owner.as_str()));
                if lease.status != Status::Conflict {
                    if let Some(node) = lease
                        .node
                        .as_deref()
                        .and_then(|key| self.node_path_of_key(key))
                    {
                        event.subjects.push(node);
                    }
                    if lease.scope.as_str().starts_with("role:") {
                        event.subjects.push(path("mailboxes", lease.scope.as_str()));
                    }
                }
            }
            event.subjects.sort();
            event.subjects.dedup();
            let records: Vec<_> = leases
                .iter()
                .map(|l| lease_value(&self.coordinator, l))
                .collect();
            event.data = if matches!(command, Command::Expire { .. } | Command::ExpireDue { .. }) {
                json!({"leases":records})
            } else {
                json!({"lease":records[0]})
            };
            if let [lease] = leases.as_slice() {
                self.wait_fields(&mut event.data, &lease.id);
            }
            return Ok(());
        }
        match (command, outcome) {
            (Command::Commit { .. }, Outcome::Committed { changeset }) => {
                let changeset = self
                    .coordinator
                    .changesets()
                    .find(|c| &c.id == changeset)
                    .ok_or_else(|| invalid("committed changeset missing"))?;
                event.kind = kind::CHANGESET_COMMITTED.into();
                event.subjects = vec![
                    path("changesets", &changeset.id.to_string()),
                    path("leases", &changeset.lease.to_string()),
                ];
                let nodes: Vec<_> = changeset
                    .changes
                    .keys()
                    .filter_map(|leaf| self.node_path(leaf.as_str()))
                    .collect();
                event.subjects.extend(nodes.iter().cloned());
                event.data = json!({"changeset":changeset_value(changeset),"nodes":nodes});
            }
            (Command::Abandon { .. }, Outcome::Abandoned { changesets })
                if !changesets.is_empty() =>
            {
                let records: Vec<_> = changesets
                    .iter()
                    .map(|id| {
                        self.coordinator
                            .changesets()
                            .find(|c| &c.id == id)
                            .map(changeset_value)
                            .ok_or_else(|| invalid("abandoned changeset missing"))
                    })
                    .collect::<Result<_, _>>()?;
                event.kind = kind::CHANGESET_ABANDONED.into();
                event.subjects = changesets
                    .iter()
                    .map(|id| path("changesets", &id.to_string()))
                    .collect();
                event.data = json!({"changesets":records});
            }
            (Command::ObserveMain { .. }, Outcome::Observed { report }) => {
                let settled: Vec<_> = report
                    .committed
                    .iter()
                    .map(|id| path("changesets", &id.to_string()))
                    .collect();
                event.kind = kind::MAIN_OBSERVED.into();
                event.subjects = vec!["/v1".into()];
                event.subjects.extend(settled.iter().cloned());
                event.subjects.extend(
                    report
                        .conflicted
                        .iter()
                        .map(|id| path("changesets", &id.to_string())),
                );
                event.subjects.extend(
                    report
                        .external
                        .iter()
                        .filter_map(|leaf| self.node_path(leaf.as_str())),
                );
                event.subjects.sort();
                event.subjects.dedup();
                event.data = json!({"commit":null,"settled":settled});
            }
            (Command::SetWork { leaf, status, .. }, Outcome::Done) => {
                let old = work_before.map(|w| &w.status);
                if old != status.as_ref()
                    && let Some(node) = self.node_path(leaf.as_str())
                {
                    event.kind = kind::NODE_STATUS_CHANGED.into();
                    event.subjects = vec![node.clone()];
                    event.data = json!({"node":node,"status":status});
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn body_str<'a>(record: &'a Record, key: &str) -> Result<&'a str, StoreError> {
    record
        .body
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("required event field missing"))
}
fn body_array<'a>(record: &'a Record, key: &str) -> Result<&'a [Value], StoreError> {
    record
        .body
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("required event list missing"))
}
fn strings(values: &[Value]) -> Result<Vec<String>, StoreError> {
    values
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| invalid("event list contains a non-string"))
        })
        .collect()
}
fn message_paths(values: &[Value]) -> Result<Vec<String>, StoreError> {
    Ok(strings(values)?
        .iter()
        .map(|id| path("messages", id))
        .collect())
}

fn message_value(m: &mail::Message) -> Value {
    let mut value = json!({"uri":path("messages",&m.message_id),"messageId":m.message_id,"seq":m.seq,"contextId":m.context_id,"kind":m.kind,"sender":m.sender,"to":m.to(),"body":if m.parts.is_some(){"present"}else{"purged"},"digest":m.digest,"size":m.size,"retention":m.retention,"sentAt":rfc3339_ms(m.sent_ms),"sentAtMs":m.sent_ms,"deliveries":m.deliveries.iter().map(|d|json!({"mailbox":d.mailbox,"state":"delivered"})).collect::<Vec<_>>()});
    if let Some(v) = &m.via {
        value["via"] = v.clone().into();
    }
    if let Some(v) = &m.room {
        value["channel"] = v.clone().into();
    }
    if !m.reference_ids.is_empty() {
        value["referenceIds"] = json!(m.reference_ids);
    }
    if let Some(v) = &m.parts {
        value["parts"] = v.clone();
    }
    if let Some(v) = &m.decision {
        value["decision"] = v.clone();
    }
    value
}
fn lease_value(state: &Coordinator, l: &Lease) -> Value {
    let mut value = json!({"uri":path("leases",&l.id.to_string()),"id":l.id.to_string(),"owner":l.owner,"scope":l.scope.as_str(),"status":l.status,"until":rfc3339_ms(l.deadline),"deadline_ms":l.deadline,"mode":l.mode});
    // Only an active shared lease shares: skip the scan of every lease for
    // the rest.
    let shares = l.mode == mdkg_coord::Mode::Shared && l.status == Status::Active;
    let others: BTreeSet<_> = if shares {
        state
            .holders(&l.scope)
            .filter(|h| h.owner != l.owner && h.mode == mdkg_coord::Mode::Shared)
            .map(|h| h.owner.clone())
            .collect()
    } else {
        BTreeSet::new()
    };
    if !others.is_empty() {
        value["shared_with"] = json!(others);
    }
    if let Some(id) = l.changeset {
        value["changeset"] = id.to_string().into();
    }
    value
}
fn changeset_value(c: &mdkg_coord::Changeset) -> Value {
    let mut value = json!({"uri":path("changesets",&c.id.to_string()),"id":c.id.to_string(),"lease":c.lease.to_string(),"owner":c.owner,"scope":c.scope.as_str(),"state":c.state,"files":c.changes.keys().map(ToString::to_string).collect::<Vec<_>>()});
    if let Some(source) = &c.source {
        value["branch"] = source.branch.clone().into();
        value["commit"] = source.commit.clone().into();
    }
    if !c.depends_on.is_empty() {
        value["depends_on"] = json!(
            c.depends_on
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
    }
    value
}
/// Whether two outcomes hold the same lists in any order: what an entry
/// journaled before 0.7 ordered scopes by their lowercase form replays to.
fn same_but_order(a: Outcome, b: Outcome) -> bool {
    fn sorted(outcome: Outcome) -> Outcome {
        match outcome {
            Outcome::Observed { mut report } => {
                report.committed.sort();
                report.conflicted.sort();
                report.external.sort();
                Outcome::Observed { report }
            }
            Outcome::Expired { mut leases } => {
                leases.sort();
                Outcome::Expired { leases }
            }
            Outcome::Abandoned { mut changesets } => {
                changesets.sort();
                Outcome::Abandoned { changesets }
            }
            other => other,
        }
    }
    sorted(a) == sorted(b)
}

fn refusal_code(error: &mdkg_coord::Error) -> &'static str {
    use mdkg_coord::Error::*;
    match error {
        Held(_) => "coord.lease_held",
        CasFailed => "coord.cas_failed",
        PastDeadline => "coord.past_deadline",
        NotOwner => "coord.not_owner",
        NotActive | NotConfirmed => "coord.not_active",
        AlreadySettled(_) => "coord.already_settled",
        ObservationRaced(_) => "coord.observation_raced",
        KeyReused(_) => "coord.key_reused",
        DuplicateLease(_) => "coord.duplicate_lease",
        HeldBySession(_) => "coord.held_by_session",
        UnknownLease => "coord.unknown_lease",
        UnknownChangeset(_) => "coord.unknown_changeset",
        OutOfScope(_) => "coord.out_of_scope",
        Offline | AlreadyConfirmed | AlreadyRegistered(_) | NotDue => "coord.store_failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Store, Upgrade};
    use mdkg_coord::{LeaseId, Mode, Request, Scope};

    const GRAPH: &str = "0192f3a4-0000-7000-8000-000000000c01";
    const NODE: &str = "task-0192f3a4-0000-7000-8000-00000000c101";

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("mdkg-api-events-{}-{time}-{n}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            let f = Self(path);
            drop(f.store());
            f
        }
        fn path(&self) -> PathBuf {
            self.0.join("coord.sqlite")
        }
        fn store(&self) -> Store {
            Store::open_with(&self.path(), 1000, Upgrade::Allow).unwrap()
        }
        /// A reader that uses this build's saved states and saves none.
        fn reader(&self, after: Option<&str>) -> Reader {
            Reader::open_with(&self.path(), GRAPH, after, Checkpoints::read()).unwrap()
        }
        fn events(&self) -> Vec<Event> {
            let mut r = self.reader(Some("start"));
            let mut events = Vec::new();
            loop {
                let page = r.poll(2).unwrap();
                events.extend(page.events);
                if !page.more {
                    return events;
                }
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn event_reads_of_absent_stores_are_consistent_and_nonmutating() {
        let f = Fixture::new();
        let mut reader = f.reader(None);
        std::fs::remove_file(f.path()).unwrap();
        for kind in ["missing", "zero", "header"] {
            match kind {
                "zero" => {
                    std::fs::write(f.path(), b"").unwrap();
                    for suffix in ["-wal", "-shm", "-journal"] {
                        std::fs::write(f.0.join(format!("coord.sqlite{suffix}")), suffix).unwrap();
                    }
                }
                "header" => {
                    let conn = Connection::open(f.path()).unwrap();
                    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
                    drop(conn);
                }
                _ => {}
            }
            let snapshot = || {
                std::fs::read_dir(&f.0)
                    .unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        (entry.file_name(), std::fs::read(entry.path()).unwrap())
                    })
                    .collect::<BTreeMap<_, _>>()
            };
            let before = snapshot();
            let absent = |error: StoreError| {
                assert!(matches!(&error, StoreError::ReadAbsent), "{kind}: {error}");
                // Store errors name no command; the CLI's hint does.
                assert!(!error.to_string().contains("msg inbox"), "{error}");
            };
            absent(head(&f.path()).unwrap_err());
            for error in [
                Reader::open(&f.path(), GRAPH, None).unwrap_err(),
                reader.poll(1).unwrap_err(),
            ] {
                let ReadError::Store(error) = error else {
                    panic!("unexpected cursor error: {error:?}");
                };
                absent(error);
            }
            let after = snapshot();
            if kind == "header" {
                // Contract B: SQLite may create/rebuild WAL-index caches even
                // for a reader. The database's logical state stays unchanged.
                assert_eq!(
                    after.get(std::ffi::OsStr::new("coord.sqlite")),
                    before.get(std::ffi::OsStr::new("coord.sqlite"))
                );
            } else {
                assert_eq!(after, before, "{kind}");
            }
            for entry in std::fs::read_dir(&f.0).unwrap() {
                std::fs::remove_file(entry.unwrap().path()).unwrap();
            }
        }
    }

    /// `entry.open`, `entry.change` and `ledger.settle` records map to
    /// `mdkg.entry.opened`, `mdkg.entry.changed` and `mdkg.ledger.settled`,
    /// the node their subject and the record their data; one naming no node
    /// id, or with no `node` string at all, stays a plain record event.
    #[test]
    fn ledger_records_map_to_entry_and_settle_events() {
        let f = Fixture::new();
        let store = f.store();
        for (kind, node) in [
            ("entry.open", json!(NODE)),
            ("entry.change", json!(NODE)),
            ("ledger.settle", json!(NODE)),
            ("ledger.settle", json!("not a node")),
            ("entry.change", Value::Null),
            ("ledger.settle", json!(7)),
        ] {
            let mut body = json!({"node": node, "entry": "F1", "to": "open"});
            if node.is_null() {
                body.as_object_mut().unwrap().remove("node");
            }
            let refs = node
                .as_str()
                .map(|n| vec![mdkg_log::record::node_ref(n)])
                .unwrap_or_default();
            crate::log::append(
                &store.conn,
                "rev",
                kind,
                refs,
                body.as_object().unwrap().clone(),
            )
            .unwrap();
        }
        let events = f.events();
        let tail: Vec<&Event> = events.iter().rev().take(6).rev().collect();
        let subject = format!("/v1/graphs/{GRAPH}/nodes/{NODE}");
        for (event, kind) in tail.iter().zip([
            "mdkg.entry.opened",
            "mdkg.entry.changed",
            "mdkg.ledger.settled",
        ]) {
            assert_eq!(event.kind, kind);
            let mut expected = vec![subject.clone()];
            if kind != "mdkg.ledger.settled" {
                expected.push(path("agents", "rev"));
            }
            assert_eq!(event.subjects, expected);
            assert_eq!(event.data["node"], subject.as_str());
            assert_eq!(event.data["record"]["entry"], "F1");
        }
        for event in &tail[3..] {
            assert_eq!(event.kind, "mdkg.record.appended", "{event:?}");
        }
    }

    /// A session's boot and moves map to `mdkg.session.boot` and
    /// `mdkg.session.<state>`, about the session and its task's node.
    #[test]
    fn session_records_map_to_session_events() {
        use crate::session::{OpenSpec, State, TransitionSpec};
        let f = Fixture::new();
        let mut store = f.store();
        store.session_boot("svc", "boot-a", Some(7), 1).unwrap();
        let spec = OpenSpec {
            key: "k".into(),
            kind: "worker".into(),
            task: Some(NODE.into()),
            ..OpenSpec::default()
        };
        let id = "01a1e500-0000-7000-8000-000000000001";
        store
            .session_open("svc", 1, &spec, 2, || id.into())
            .unwrap();
        let start = TransitionSpec {
            session_id: id.into(),
            to: Some(State::Starting),
            key: Some("l1".into()),
            ..TransitionSpec::default()
        };
        store.session_transition("svc", 1, &start, 3).unwrap();
        store.session_boot("svc", "boot-a", Some(8), 4).unwrap();
        let events = f.events();
        let kinds: Vec<&str> = events
            .iter()
            .filter(|e| e.kind.starts_with("mdkg.session."))
            .map(|e| e.kind.as_str())
            .collect();
        assert_eq!(
            kinds,
            [
                "mdkg.session.boot",
                "mdkg.session.planned",
                "mdkg.session.starting",
                "mdkg.session.boot",
                "mdkg.session.interrupted"
            ]
        );
        let last = events.last().unwrap();
        assert!(last.subjects.contains(&format!("/v1/sessions/{id}")));
        assert!(
            last.subjects
                .contains(&format!("/v1/graphs/{GRAPH}/nodes/{NODE}"))
        );
        assert!(last.subjects.contains(&path("agents", "svc")));
        assert_eq!(last.data["reason"], "gap");
        assert_eq!(last.data["from"], "starting");
    }

    /// A queue item's moves map to `mdkg.queue.<state>`, about the item
    /// and the node its subject names.
    #[test]
    fn queue_records_map_to_queue_events() {
        use crate::queue::{ClaimSpec, EnqueueSpec};
        let f = Fixture::new();
        let mut store = f.store();
        store.session_boot("svc", "boot-a", Some(7), 1).unwrap();
        let spec = EnqueueSpec {
            key: "k".into(),
            kind: "review_requested".into(),
            class: "review".into(),
            priority: 1,
            subject: NODE.into(),
            handler: "rule".into(),
            agent: Some("l-one".into()),
            deadline_ms: None,
        };
        let id = "01a1e700-0000-7000-8000-000000000001";
        store
            .queue_enqueue("svc", 1, &spec, 2, || id.into())
            .unwrap();
        let claim = ClaimSpec {
            by: "svc".into(),
            limit: 1,
            ..ClaimSpec::default()
        };
        store.queue_claim("svc", 1, &claim, 3).unwrap();
        store.session_boot("svc", "boot-a", Some(8), 4).unwrap();
        store.queue_claim("svc", 2, &claim, 5).unwrap();
        store.queue_complete("svc", 2, id, None, None, 6).unwrap();
        let events = f.events();
        let kinds: Vec<&str> = events
            .iter()
            .filter(|e| e.kind.starts_with("mdkg.queue."))
            .map(|e| e.kind.as_str())
            .collect();
        assert_eq!(
            kinds,
            [
                "mdkg.queue.open",
                "mdkg.queue.claimed",
                "mdkg.queue.open",
                "mdkg.queue.claimed",
                "mdkg.queue.done"
            ]
        );
        let requeued = events
            .iter()
            .filter(|e| e.kind == "mdkg.queue.open")
            .nth(1)
            .unwrap();
        assert_eq!(requeued.data["reason"], "requeue");
        assert_eq!(requeued.data["from"], "claimed");
        let last = events.last().unwrap();
        assert!(last.subjects.contains(&format!("/v1/queue/{id}")));
        assert!(
            last.subjects
                .contains(&format!("/v1/graphs/{GRAPH}/nodes/{NODE}"))
        );
        assert_eq!(last.data["agent"], "l-one");
        assert_eq!(last.data["incarnation"], 2);
        // K3 R1: every move names the agent it's for, and a claim its
        // claimer too.
        for event in events.iter().filter(|e| e.kind.starts_with("mdkg.queue.")) {
            assert!(
                event.subjects.contains(&"/v1/agents/l-one".to_owned()),
                "{event:?}"
            );
        }
        assert!(last.subjects.contains(&"/v1/agents/svc".to_owned()));
        let opened = events.iter().find(|e| e.kind == "mdkg.queue.open").unwrap();
        assert_eq!(
            opened.subjects,
            vec![
                format!("/v1/queue/{id}"),
                format!("/v1/graphs/{GRAPH}/nodes/{NODE}"),
                "/v1/agents/l-one".to_owned()
            ]
        );
    }

    /// K3 R2: a ledger record about a review round also names the agents
    /// it's for, its reviewers and its requester (the `review_request`'s
    /// sender), once each; another entry's record names none.
    #[test]
    fn review_round_records_name_their_reviewers_and_requester() {
        let f = Fixture::new();
        let mut store = f.store();
        let mut request = sent("request-1");
        request.kind = "review_request".into();
        request.sender = "worker".into();
        request.sender_mailboxes = vec!["worker".into()];
        request.to = mail::To::Mailboxes(vec!["rev".into()]);
        store.send(&request).unwrap();
        for (entry, kind) in [("V1", "review"), ("F1", "finding")] {
            let body = json!({
                "node": NODE,
                "entry": entry,
                "op": "complete",
                "to": "closed",
                "snapshot": {
                    "kind": kind,
                    "reviewers": ["rev", "role:reviewer", "rev"],
                    "request": "request-1",
                },
            });
            crate::log::append(
                &store.conn,
                "rev",
                "entry.change",
                vec![mdkg_log::record::node_ref(NODE)],
                body.as_object().unwrap().clone(),
            )
            .unwrap();
        }
        let events = f.events();
        let node = format!("/v1/graphs/{GRAPH}/nodes/{NODE}");
        let round = &events[events.len() - 2];
        assert_eq!(round.kind, "mdkg.entry.changed");
        assert_eq!(
            round.subjects,
            vec![
                node.clone(),
                "/v1/agents/rev".to_owned(),
                "/v1/agents/role%3Areviewer".to_owned(),
                "/v1/agents/worker".to_owned()
            ]
        );
        assert_eq!(
            events.last().unwrap().subjects,
            vec![node, path("agents", "rev")]
        );
    }

    fn claim(owner: &str, scope: &str, key: Option<&str>) -> Command {
        Command::Claim {
            owner: owner.into(),
            scope: Scope::new(scope),
            mode: Mode::Exclusive,
            now: 0,
            request: key.map(|key| Request {
                key: key.into(),
                valid_until: 1000,
            }),
            node: None,
            branch: None,
        }
    }
    fn id(outcome: Outcome) -> LeaseId {
        match outcome {
            Outcome::Lease { lease } => lease,
            other => panic!("not a lease: {other:?}"),
        }
    }
    fn sent(name: &str) -> mail::Outgoing {
        mail::Outgoing {
            message_id: name.into(),
            context_id: None,
            kind: "note".into(),
            sender: "a".into(),
            via: None,
            to: mail::To::Mailboxes(vec!["b".into()]),
            reference_ids: vec![],
            parts: json!([{"kind":"text","text":"untrusted fixture body"}]),
            retention: mail::Retention::PurgeOnAck,
            sender_mailboxes: vec!["a".into()],
            human_hold_days: 7,
            now_ms: 1,
        }
    }

    #[test]
    fn lease_events_carry_the_holder_requester_and_wait() {
        let f = Fixture::new();
        let mut store = f.store();
        let at = |owner: &str, now| Command::Claim {
            owner: owner.into(),
            scope: Scope::new("file"),
            mode: Mode::Exclusive,
            now,
            request: None,
            node: None,
            branch: None,
        };
        let held = id(store.execute(&at("a", 0)).unwrap());
        store.execute(&at("b", 10)).unwrap();
        store
            .execute(&Command::Release {
                owner: "a".into(),
                lease: held.clone(),
                now: 50,
            })
            .unwrap();
        let granted = id(store.execute(&at("b", 70)).unwrap());
        let events = f.events();
        let refused = events
            .iter()
            .find(|e| e.kind == "mdkg.lease.refused")
            .expect("a refusal event");
        assert!(refused.subjects.contains(&path("agents", "b")));
        assert_eq!(refused.data["requester"], "b");
        assert_eq!(
            refused.data["holder"],
            json!({"owner":"a","lease":held.to_string()})
        );
        let claims: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "mdkg.lease.claimed")
            .collect();
        assert_eq!(claims.len(), 2);
        assert!(claims[0].data.get("wait_ms").is_none(), "{:?}", claims[0]);
        assert_eq!(claims[1].data["lease"]["id"], granted.to_string());
        assert_eq!(claims[1].data["wait_ms"], 60);
    }

    #[test]
    fn history_is_one_event_per_record_with_lease_states_refusals_and_noops() {
        let f = Fixture::new();
        let mut store = f.store();
        let lease = id(store.execute(&claim("a", "file", Some("once"))).unwrap());
        store.execute(&claim("a", "file", Some("once"))).unwrap();
        let conflict = match store.execute(&claim("b", "file", None)).unwrap() {
            Outcome::Refused {
                error: mdkg_coord::Error::Held(lease),
            } => lease,
            other => panic!("expected conflict, got {other:?}"),
        };
        store
            .execute(&Command::Release {
                owner: "b".into(),
                lease: lease.clone(),
                now: 1,
            })
            .unwrap();
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease: lease.clone(),
                now: 100,
            })
            .unwrap();
        store
            .execute(&Command::Release {
                owner: "a".into(),
                lease: lease.clone(),
                now: 101,
            })
            .unwrap();
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease,
                now: 102,
            })
            .unwrap();
        let events = f.events();
        assert_eq!(events.len(), store.log_head().unwrap().0 as usize);
        assert_eq!(
            events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            [
                "mdkg.record.appended",
                "mdkg.lease.claimed",
                "mdkg.record.appended",
                "mdkg.lease.refused",
                "mdkg.record.appended",
                "mdkg.lease.renewed",
                "mdkg.lease.released",
                "mdkg.record.appended"
            ]
        );
        assert_eq!(events[1].data["lease"]["status"], "active");
        assert_eq!(events[1].data["lease"]["deadline_ms"], 1000);
        assert_eq!(events[2].data["refused"], false);
        assert_eq!(events[3].data["lease"]["id"], conflict.to_string());
        assert_eq!(events[3].data["lease"]["status"], "conflict");
        assert_eq!(events[4].data["refused"], true);
        assert_eq!(events[4].data["code"], "coord.not_owner");
        assert_eq!(events[5].data["lease"]["deadline_ms"], 1100);
        assert_eq!(events[6].data["lease"]["status"], "released");
        assert_eq!(events[7].data["refused"], true);
        for (index, event) in events.iter().enumerate() {
            assert_eq!(Cursor::parse(&event.cursor).unwrap().seq, index as u64 + 1);
            assert!(event.durable);
        }
        let replay = f.events();
        assert_eq!(
            events.iter().map(|e| e.value()).collect::<Vec<_>>(),
            replay.iter().map(|e| e.value()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn channel_membership_and_message_deliveries_are_historical_bodies_are_current() {
        let f = Fixture::new();
        let mut store = f.store();
        store.room_create("dev", "a", &["b".into()], 1).unwrap();
        let mut out = sent("message-1");
        out.to = mail::To::Room("dev".into());
        store.send(&out).unwrap();
        store
            .room_join("dev", &["c".into()], "a", &["a".into()], 3)
            .unwrap();
        store
            .room_leave("dev", &["b".into()], "a", &["a".into()], false)
            .unwrap();
        let message = store.message("message-1", 4).unwrap();
        store
            .mark_shown(&[mail::Shown::of(&message)], &["b".into()], 4)
            .unwrap();
        store
            .ack(&["message-1".into()], &["b".into()], "b", None, None, 5)
            .unwrap();
        let events = f.events();
        assert_eq!(events[1].data["channel"]["members"], json!(["a", "b"]));
        assert_eq!(events[1].data["channel"]["last_seq"], 0);
        let message = &events[2].data["message"];
        assert_eq!(message["channel"], "dev");
        assert!(
            message.get("room").is_none(),
            "new API records use channel only"
        );
        assert_eq!(message["to"], json!(["b"]));
        assert_eq!(
            message["deliveries"],
            json!([{"mailbox":"b","state":"delivered"}])
        );
        assert_eq!(message["body"], "purged");
        assert!(message.get("parts").is_none());
        assert_eq!(events[3].data["channel"]["members"], json!(["a", "b", "c"]));
        assert_eq!(events[3].data["channel"]["last_seq"], 1);
        assert_eq!(events[4].data["channel"]["members"], json!(["a", "c"]));
        // The first showing is a record of its own, then the ack, with
        // each delivery's time since send.
        assert_eq!(events[5].data["kind"], "msg.shown");
        let acked = &events[6].data["acked"][0];
        assert_eq!(acked["message"], "/v1/messages/message-1");
        assert_eq!(acked["mailbox"], "/v1/mailboxes/b");
        assert!(acked["age_ms"].is_u64(), "{acked}");
    }

    #[test]
    fn resume_and_replay_preserve_the_same_sequence() {
        let f = Fixture::new();
        let mut store = f.store();
        for n in 0..7 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        let all = f.events();
        for split in 0..all.len() {
            let mut resumed = f.reader(Some(&all[split].cursor));
            let page = resumed.poll(100).unwrap();
            assert!(!page.more);
            assert_eq!(
                all[split + 1..]
                    .iter()
                    .map(Event::value)
                    .collect::<Vec<_>>(),
                page.events.iter().map(Event::value).collect::<Vec<_>>()
            );
        }
        let mut live = f.reader(None);
        assert!(live.poll(100).unwrap().events.is_empty());
        store.execute(&claim("a", "later", None)).unwrap();
        assert_eq!(live.poll(100).unwrap().events.len(), 1);
    }

    /// Every event from the start, read by a reader that saves its state
    /// every `every` records.
    fn saved_events(f: &Fixture, every: u64) -> Vec<Event> {
        let mut r = Reader::open_with(
            &f.path(),
            GRAPH,
            Some("start"),
            Checkpoints::save().every(every),
        )
        .unwrap();
        let mut events = Vec::new();
        loop {
            let page = r.poll(64).unwrap();
            events.extend(page.events);
            if !page.more {
                return events;
            }
        }
    }

    fn checkpoint_rows(f: &Fixture) -> Vec<(String, i64)> {
        let conn = Connection::open(f.path()).unwrap();
        let mut stmt = conn
            .prepare("SELECT version, seq FROM event_checkpoints ORDER BY seq")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// R2: a resume replays only the records after the nearest saved
    /// state, however long the history before it, and reads the same
    /// events as a replay from the start.
    #[test]
    fn a_resume_replays_only_the_records_after_the_nearest_saved_state() {
        let mut replayed = Vec::new();
        for claims in [40, 400] {
            let f = Fixture::new();
            let mut store = f.store();
            // A channel and a node lease before the first save, so the
            // saved states carry channel membership and the node map, and
            // the events after a resume derive from them.
            let leaf = Scope::new(".mdkg/work/task.md");
            store.room_create("dev", "a", &["b".into()], 1).unwrap();
            let work = |status: &str, now| Command::SetWork {
                leaf: leaf.clone(),
                status: Some(status.into()),
                changeset: None,
                actor: "a".into(),
                now,
            };
            store.execute(&work("review", 0)).unwrap();
            let mut command = claim("a", leaf.as_str(), None);
            if let Command::Claim { node, .. } = &mut command {
                *node = Some(format!(".mdkg/work#{NODE}"));
            }
            store.execute(&command).unwrap();
            for n in 0..claims {
                store
                    .execute(&claim("a", &format!("file-{n}"), None))
                    .unwrap();
            }
            let mut out = sent("late");
            out.to = mail::To::Room("dev".into());
            store.send(&out).unwrap();
            store
                .room_join("dev", &["c".into()], "a", &["a".into()], 3)
                .unwrap();
            store.execute(&work("blocked", 1)).unwrap();
            store.execute(&claim("b", "file-0", None)).unwrap();
            drop(store);
            let all = saved_events(&f, 10);
            let tail = &all[all.len() - 4..];
            assert!(
                tail.iter().any(|e| e.kind == "mdkg.node.status_changed"
                    && e.data["node"] == format!("/v1/graphs/{GRAPH}/nodes/{NODE}")),
                "{tail:?}"
            );
            assert!(
                tail.iter()
                    .any(|e| e.data["channel"]["members"] == json!(["a", "b", "c"])),
                "{tail:?}"
            );
            let rows = checkpoint_rows(&f);
            let points = all.len() / 10;
            assert_eq!(
                rows.len(),
                points.min(CHECKPOINTS_KEPT as usize),
                "{rows:?}"
            );
            assert!(
                rows.iter()
                    .all(|(v, s)| *v == Checkpoints::key() && s % 10 == 0)
            );
            for back in [1, 4, 9, 15] {
                let split = all.len() - back;
                let mut resumed = f.reader(Some(&all[split - 1].cursor));
                assert!(resumed.replayed() < 10, "{} back", back);
                let mut events = Vec::new();
                loop {
                    let page = resumed.poll(64).unwrap();
                    events.extend(page.events);
                    if !page.more {
                        break;
                    }
                }
                assert_eq!(
                    all[split..].iter().map(Event::value).collect::<Vec<_>>(),
                    events.iter().map(Event::value).collect::<Vec<_>>(),
                    "{claims} claims, {back} back"
                );
                if back == 4 {
                    replayed.push(resumed.replayed());
                }
            }
            // Following from the head starts from a saved state too.
            assert!(f.reader(None).replayed() < 10);
        }
        // Ten times the history replays no more on a resume.
        assert_eq!(replayed[0], replayed[1], "{replayed:?}");
    }

    /// A save is derived data only: no record, no event. A reader that
    /// only reads leaves the store byte-identical. With no follower over a
    /// span, a resume replays from the last save before it, no further.
    #[test]
    fn saves_append_nothing_reads_write_nothing_and_a_gap_replays_from_the_last_save() {
        let f = Fixture::new();
        let mut store = f.store();
        for n in 0..25 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        let head_before = head(&f.path()).unwrap();
        let before = f.events();
        let saved = saved_events(&f, 10);
        assert_eq!(
            head(&f.path()).unwrap(),
            head_before,
            "a save appends no record"
        );
        assert_eq!(saved.len(), before.len(), "a save makes no event");
        let last_save = checkpoint_rows(&f).last().unwrap().1 as u64;
        // A span no follower read.
        for n in 25..60 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        drop(store);
        let bytes = std::fs::read(f.path()).unwrap();
        let all = f.events();
        let cursor = &all[all.len() - 2].cursor;
        let mut resumed = f.reader(Some(cursor));
        let at: u64 = cursor.split('.').nth(3).unwrap().parse().unwrap();
        assert_eq!(resumed.replayed(), at - last_save);
        assert_eq!(resumed.poll(64).unwrap().events.len(), 1);
        assert_eq!(resumed.take_save_failure(), None);
        assert_eq!(
            std::fs::read(f.path()).unwrap(),
            bytes,
            "reads write nothing"
        );
    }

    /// A save that can't be made fails nothing: the read goes on, and the
    /// reader says why once.
    #[test]
    fn a_failed_save_is_reported_and_the_read_goes_on() {
        let f = Fixture::new();
        let mut store = f.store();
        for n in 0..12 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        // A writer holds the store for the whole read.
        let blocker = Connection::open(f.path()).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut r = Reader::open_with(
            &f.path(),
            GRAPH,
            Some("start"),
            Checkpoints::save().every(5),
        )
        .unwrap();
        let page = r.poll(64).unwrap();
        assert!(!page.events.is_empty());
        assert!(r.take_save_failure().is_some());
        assert_eq!(r.take_save_failure(), None);
        blocker.execute_batch("ROLLBACK").unwrap();
        drop(store);
    }

    #[test]
    fn the_save_connection_takes_the_stores_durable_settings() {
        let f = Fixture::new();
        let conn = checkpoint_writer(&f.path()).unwrap();
        let pragma = |name: &str| -> i64 {
            conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(
            (
                pragma("synchronous"),
                pragma("fullfsync"),
                pragma("checkpoint_fullfsync")
            ),
            (2, 1, 1),
            "FULL, fullfsync and checkpoint_fullfsync"
        );
    }

    #[test]
    fn without_a_usable_saved_state_a_resume_replays_from_the_start() {
        let f = Fixture::new();
        let mut store = f.store();
        for n in 0..30 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        drop(store);
        // A reader that only reads saves nothing.
        let all = f.events();
        let cursor = all[all.len() - 2].cursor.clone();
        let full = f.reader(Some(&cursor)).replayed();
        assert_eq!(full as usize, all.len() - 1);
        let saved = saved_events(&f, 10);
        assert_eq!(
            saved.iter().map(Event::value).collect::<Vec<_>>(),
            all.iter().map(Event::value).collect::<Vec<_>>()
        );
        assert!(f.reader(Some(&cursor)).replayed() < 10);
        // A saved state from another build, one whose record the log no
        // longer holds, or one that doesn't parse is passed over.
        let conn = Connection::open(f.path()).unwrap();
        for spoil in [
            "UPDATE event_checkpoints SET version = 'other'",
            "UPDATE event_checkpoints SET hash = 'sha256:' || substr(hash, 8, 10)",
            "UPDATE event_checkpoints SET replay = '{\"nodes\": 1}'",
        ] {
            conn.execute_batch("CREATE TABLE kept AS SELECT * FROM event_checkpoints")
                .unwrap();
            conn.execute_batch(spoil).unwrap();
            let r = f.reader(Some(&cursor));
            assert_eq!(r.replayed(), full, "{spoil}");
            conn.execute_batch(
                "DELETE FROM event_checkpoints; \
                 INSERT INTO event_checkpoints SELECT * FROM kept; DROP TABLE kept",
            )
            .unwrap();
        }
        assert!(f.reader(Some(&cursor)).replayed() < 10);
    }

    /// Saved states are keyed by the replay format alone: a state any build
    /// of this format saved is read, so a new build resumes from the last
    /// save. One in another format, such as format 1's (keyed by a build's
    /// commit), is passed over with a reason, and the read is the same.
    #[test]
    fn states_of_this_format_serve_every_build_and_others_are_passed_over_with_a_reason() {
        let f = Fixture::new();
        let mut store = f.store();
        for n in 0..30 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        drop(store);
        let all = f.events();
        let cursor = all[all.len() - 2].cursor.clone();
        let full = f.reader(Some(&cursor)).replayed();
        assert_eq!(full as usize, all.len() - 1);
        // No saves at all: a replay from the start, and nothing to explain.
        assert_eq!(f.reader(Some(&cursor)).take_passed_over(), None);
        saved_events(&f, 10);
        let mut reused = f.reader(Some(&cursor));
        assert!(reused.replayed() < 10);
        assert_eq!(reused.take_passed_over(), None);
        let conn = Connection::open(f.path()).unwrap();
        for (key, format) in [
            ("0123456789abcdef0123456789abcdef01234567+1", "1"),
            ("format-1", "1"),
            ("format-2", "2"),
            ("format-4", "4"),
        ] {
            conn.execute_batch("CREATE TABLE kept AS SELECT * FROM event_checkpoints")
                .unwrap();
            conn.execute("UPDATE event_checkpoints SET version = ?1", [key])
                .unwrap();
            let mut r = f.reader(Some(&cursor));
            assert_eq!(r.replayed(), full, "{key}");
            let why = r.take_passed_over().unwrap();
            assert!(
                why.contains(&format!("replay format {format}"))
                    && why.contains(&format!("reads format {REPLAY_FORMAT}")),
                "{key}: {why}"
            );
            assert_eq!(r.take_passed_over(), None, "taken once");
            let mut events = Vec::new();
            loop {
                let page = r.poll(64).unwrap();
                events.extend(page.events);
                if !page.more {
                    break;
                }
            }
            assert_eq!(
                events.iter().map(Event::value).collect::<Vec<_>>(),
                all[all.len() - 1..]
                    .iter()
                    .map(Event::value)
                    .collect::<Vec<_>>(),
                "{key}"
            );
            conn.execute_batch(
                "DELETE FROM event_checkpoints; \
                 INSERT INTO event_checkpoints SELECT * FROM kept; DROP TABLE kept",
            )
            .unwrap();
        }
        let none = Reader::open_with(&f.path(), GRAPH, Some(&cursor), Checkpoints::none()).unwrap();
        assert_eq!(none.replayed(), full);
    }

    /// Real scale (run by hand, `--run-ignored only`, release profile):
    /// with `MDKG_EVENT_REPLAY_SCALE_STORE` naming a copy of a large
    /// coordinator store, a first open with no state of this format
    /// replays the log once and saves states; the next open, as any later
    /// build makes it (the key names no build), starts from the newest
    /// save and opens in under 5 s.
    #[test]
    #[ignore]
    fn a_later_build_opens_fast_at_real_scale() {
        let Some(copy) = std::env::var_os("MDKG_EVENT_REPLAY_SCALE_STORE") else {
            eprintln!("MDKG_EVENT_REPLAY_SCALE_STORE is unset: nothing to measure");
            return;
        };
        let path = PathBuf::from(copy);
        let open = || {
            let started = std::time::Instant::now();
            let mut r = Reader::open_with(&path, GRAPH, None, Checkpoints::save()).unwrap();
            let took = started.elapsed();
            assert_eq!(r.take_save_failure(), None);
            (took, r.replayed(), r.take_passed_over())
        };
        let (cold, cold_replayed, why) = open();
        eprintln!("first open: {cold:?}, {cold_replayed} records replayed; passed over: {why:?}");
        let (warm, warm_replayed, why) = open();
        eprintln!("next open: {warm:?}, {warm_replayed} records replayed; passed over: {why:?}");
        assert!(warm_replayed <= CHECKPOINT_EVERY, "{warm_replayed}");
        assert!(warm < std::time::Duration::from_secs(5), "{warm:?}");
    }

    /// The cold replay at real scale, by hand: on a copy of a real store
    /// (MDKG_EVENT_REPLAY_SCALE_STORE) with no saved state of this format,
    /// how long the first open takes (a full replay that saves states, as
    /// the first `msg watch` after an install makes it), and a digest of
    /// every event derived over the whole log, from the start. Compare
    /// the digest across builds: a change to how events are derived
    /// changes it.
    #[test]
    #[ignore]
    fn a_cold_replay_at_real_scale() {
        let Some(copy) = std::env::var_os("MDKG_EVENT_REPLAY_SCALE_STORE") else {
            eprintln!("MDKG_EVENT_REPLAY_SCALE_STORE is unset: nothing to measure");
            return;
        };
        let path = PathBuf::from(copy);
        let started = std::time::Instant::now();
        let mut r = Reader::open_with(&path, GRAPH, None, Checkpoints::save()).unwrap();
        let cold = started.elapsed();
        assert_eq!(r.take_save_failure(), None);
        eprintln!(
            "cold open: {cold:?}, {} records replayed; passed over: {:?}",
            r.replayed(),
            r.take_passed_over()
        );
        let started = std::time::Instant::now();
        let mut r = Reader::open(&path, GRAPH, Some("start")).unwrap();
        let (mut digest, mut events) = (String::new(), 0u64);
        loop {
            let page = r.poll(10_000).unwrap();
            for e in &page.events {
                let text = format!("{digest}\n{}", e.value());
                digest = mdkg_format::Digest::of_bytes(text.as_bytes()).to_string();
                events += 1;
            }
            if !page.more {
                break;
            }
        }
        eprintln!(
            "every event from the start: {events} events in {:?}; digest {digest}",
            started.elapsed()
        );
    }

    /// Every coordinator command by name. The match has no wildcard: a new
    /// command fails to compile here until it is named, and then the
    /// replay format test fails until its history runs it.
    fn op(command: &Command) -> &'static str {
        match command {
            Command::Register { .. } => "register",
            Command::Claim { .. } => "claim",
            Command::Heartbeat { .. } => "heartbeat",
            Command::Release { .. } => "release",
            Command::Hold { .. } => "hold",
            Command::Expire { .. } => "expire",
            Command::ExpireDue { .. } => "expire_due",
            Command::Commit { .. } => "commit",
            Command::Reconcile { .. } => "reconcile",
            Command::ObserveMain { .. } => "observe_main",
            Command::Abandon { .. } => "abandon",
            Command::PruneRequests { .. } => "prune_requests",
            Command::IssueAlias { .. } => "issue_alias",
            Command::SetWork { .. } => "set_work",
        }
    }
    const OPS: [&str; 14] = [
        "abandon",
        "claim",
        "commit",
        "expire",
        "expire_due",
        "heartbeat",
        "hold",
        "issue_alias",
        "observe_main",
        "prune_requests",
        "reconcile",
        "register",
        "release",
        "set_work",
    ];
    /// The record kinds whose replay changes the saved state besides the
    /// coordinator's journal entries ([`Replay::event`]): one more joins
    /// this list and the history below.
    const STATE_KINDS: [&str; 6] = [
        "log.genesis",
        "log.import",
        "msg.send",
        "room.create",
        "room.join",
        "room.leave",
    ];

    /// A history that runs every coordinator command (each to an effect)
    /// and every other record kind that changes the replay state; the
    /// commands it ran, by [`op`].
    fn every_replay_path(f: &Fixture) -> BTreeSet<&'static str> {
        let mut store = f.store();
        let mut ran = BTreeSet::new();
        let mut run = |store: &mut Store, command: Command| -> Outcome {
            ran.insert(op(&command));
            let outcome = store.execute(&command).unwrap();
            assert!(
                matches!(outcome, Outcome::Refused { .. })
                    == matches!(&command, Command::Claim { owner, .. } if owner == "b")
                        | matches!(&command, Command::Release { owner, .. } if owner == "b"),
                "{command:?}: {outcome:?}"
            );
            outcome
        };
        let leaf = Scope::new(".mdkg/work/task.md");
        run(
            &mut store,
            Command::Register {
                leaf: leaf.clone(),
                content: "before".into(),
            },
        );
        store.room_create("dev", "a", &["b".into()], 1).unwrap();
        let work = |status: &str, changeset, now| Command::SetWork {
            leaf: leaf.clone(),
            status: Some(status.into()),
            changeset,
            actor: "a".into(),
            now,
        };
        run(&mut store, work("review", None, 0));
        let mut command = claim("a", leaf.as_str(), Some("node"));
        if let Command::Claim { node, .. } = &mut command {
            *node = Some(format!(".mdkg/work#{NODE}"));
        }
        let node_lease = id(run(&mut store, command));
        let lease = id(run(&mut store, claim("a", "file", Some("once"))));
        run(&mut store, claim("a", "file", Some("once")));
        run(&mut store, claim("b", "file", None));
        run(
            &mut store,
            Command::Heartbeat {
                owner: "a".into(),
                lease: lease.clone(),
                now: 100,
            },
        );
        run(
            &mut store,
            Command::Release {
                owner: "b".into(),
                lease: lease.clone(),
                now: 101,
            },
        );
        run(
            &mut store,
            Command::IssueAlias {
                prefix: "task".into(),
                node: NODE.into(),
                floor: 7,
            },
        );
        let changeset = match run(
            &mut store,
            Command::Commit {
                owner: "a".into(),
                lease: node_lease,
                changes: BTreeMap::from([(leaf.clone(), Some("after".into()))]),
                source: None,
                now: 102,
                landed: false,
            },
        ) {
            Outcome::Committed { changeset } => changeset,
            other => panic!("{other:?}"),
        };
        let generation = store.coordinator().unwrap().generation();
        run(
            &mut store,
            Command::ObserveMain {
                observation: mdkg_coord::Observation {
                    read_generation: generation,
                    leaves: BTreeMap::from([(leaf.clone(), "after".into())]),
                    merged: BTreeSet::new(),
                    prefix: None,
                },
            },
        );
        run(&mut store, work("done", Some(changeset), 103));
        run(
            &mut store,
            Command::Release {
                owner: "a".into(),
                lease,
                now: 103,
            },
        );
        let dropped = id(run(&mut store, claim("a", "abandon", None)));
        match run(
            &mut store,
            Command::Commit {
                owner: "a".into(),
                lease: dropped,
                changes: BTreeMap::from([(Scope::new("abandon"), Some("other".into()))]),
                source: None,
                now: 104,
                landed: false,
            },
        ) {
            Outcome::Committed { changeset } => {
                run(&mut store, Command::Abandon { changeset });
            }
            other => panic!("{other:?}"),
        }
        let one = id(run(&mut store, claim("a", "expire-one", None)));
        run(
            &mut store,
            Command::Expire {
                lease: one,
                now: 2000,
            },
        );
        run(&mut store, claim("a", "expires", None));
        // A lease a session holds: no TTL, so a renewal leaves its
        // deadline and the expiry below passes it over.
        let held = id(run(&mut store, claim("a", "held", None)));
        run(
            &mut store,
            Command::Hold {
                owner: "a".into(),
                lease: held.clone(),
                session: "run-1".into(),
            },
        );
        run(
            &mut store,
            Command::Heartbeat {
                owner: "a".into(),
                lease: held,
                now: 2001,
            },
        );
        run(&mut store, Command::ExpireDue { now: 5000 });
        run(&mut store, Command::PruneRequests { now: 5000 });
        let state = store.coordinator().unwrap();
        let mut offline = mdkg_coord::Agent::new("offline", &state);
        offline.disconnect(&state);
        offline
            .claim_offline(&Scope::new("reconcile"), 5001, 1000)
            .unwrap();
        for lease in offline.provisional() {
            run(
                &mut store,
                Command::Reconcile {
                    lease: Box::new(lease.clone()),
                    now: 5002,
                },
            );
        }
        let mut out = sent("late");
        out.to = mail::To::Room("dev".into());
        store.send(&out).unwrap();
        store
            .room_join("dev", &["c".into()], "a", &["a".into()], 3)
            .unwrap();
        store
            .room_leave("dev", &["b".into()], "a", &["a".into()], false)
            .unwrap();
        store
            .import_records(
                "import",
                &[log::Imported {
                    ts_ms: 4,
                    actor: "elsewhere".into(),
                    kind: "room.create".into(),
                    subject: vec!["room:elsewhere".into()],
                    body: serde_json::from_value(json!({"room": "elsewhere"})).unwrap(),
                }],
            )
            .unwrap();
        ran
    }

    /// The replay state after every record of `f`'s history, one line
    /// each. Each reads back to the same text, so a state a build saves
    /// holds all a reader of its format takes from it.
    fn every_state(f: &Fixture) -> String {
        let mut r =
            Reader::open_with(&f.path(), GRAPH, Some("start"), Checkpoints::none()).unwrap();
        let mut text = String::new();
        loop {
            let page = r.poll(1).unwrap();
            for event in &page.events {
                let state = r.replay.to_json().unwrap();
                let read = Replay::from_json(GRAPH, &state).unwrap();
                assert_eq!(read.to_json().unwrap(), state, "{}", event.cursor);
                text.push_str(&format!(
                    "{} {state}\n",
                    event.cursor.split('.').nth(3).unwrap(),
                ));
            }
            if !page.more {
                return text;
            }
        }
    }

    /// The replay state after every record of fixed histories, digested
    /// and pinned below with [`REPLAY_FORMAT`]. The histories run every
    /// coordinator command ([`op`]), every other record kind that changes
    /// the state ([`STATE_KINDS`]), and a store migrated from before the
    /// log whose old journal doesn't replay (an opaque span). A change to
    /// what a state holds or how a record changes it, here or in the
    /// coordinator, moves the digest; then bump the format and pin the new
    /// digest together, so no build reads a state another build's replay
    /// made differently.
    #[test]
    fn the_replay_format_pins_what_a_saved_state_holds() {
        const PINNED: (u32, &str) = (
            3,
            "sha256:e4ee026bdc80a91d56f374c65b3891ca71b48c22faae25dce8d2edfa67e5d80e",
        );
        let f = Fixture::new();
        let ran = every_replay_path(&f);
        assert_eq!(
            ran.into_iter().collect::<Vec<_>>(),
            OPS,
            "every command runs"
        );
        let conn = Connection::open(f.path()).unwrap();
        let kinds: BTreeSet<String> = conn
            .prepare("SELECT DISTINCT json_extract(record, '$.kind') FROM log")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for kind in STATE_KINDS {
            assert!(kinds.contains(kind), "{kind} in {kinds:?}");
        }
        let opaque = migrated(json!({
            "committed": [], "conflicted": [], "external": [".mdkg/README.md"],
        }));
        let reordered = migrated(json!({
            "committed": [], "conflicted": [],
            "external": [".mdkg/README.md", ".mdkg/config.json"],
        }));
        let text = [&f, &opaque, &reordered]
            .into_iter()
            .map(every_state)
            .collect::<Vec<_>>()
            .join("--\n");
        assert!(text.contains("\"opaque\":1"), "{text}");
        let digest = mdkg_format::Digest::of_bytes(text.as_bytes()).to_string();
        assert_eq!(
            (REPLAY_FORMAT, digest.as_str()),
            PINNED,
            "a replay state changed: bump REPLAY_FORMAT and pin this digest with it\n{text}"
        );
    }

    /// A saved state that doesn't replay, or doesn't parse, is passed over
    /// for a replay from the start, which reads the same events: at open
    /// when records follow it before the cursor, at the first poll when the
    /// cursor is its record. A saving reader replaces it with a good state,
    /// even one not due at its own save points; a reading reader leaves the
    /// store as it was.
    #[test]
    fn a_saved_state_that_fails_to_replay_is_passed_over_and_replaced() {
        let f = Fixture::new();
        let mut store = f.store();
        for n in 0..35 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        drop(store);
        let all = saved_events(&f, 10);
        let seq_of = |e: &Event| -> u64 { e.cursor.split('.').nth(3).unwrap().parse().unwrap() };
        let newest = checkpoint_rows(&f).last().unwrap().1;
        assert!(seq_of(all.last().unwrap()) > newest as u64 + 3);
        let conn = Connection::open(f.path()).unwrap();
        let text = |seq: i64| -> String {
            conn.query_row(
                "SELECT replay FROM event_checkpoints WHERE seq = ?1",
                [seq],
                |r| r.get(0),
            )
            .unwrap()
        };
        let good = text(newest);
        let drain = |r: &mut Reader| {
            let mut events = Vec::new();
            loop {
                let page = r.poll(4).unwrap();
                events.extend(page.events);
                if !page.more {
                    return events.iter().map(Event::value).collect::<Vec<_>>();
                }
            }
        };
        for spoil in [
            // A journal position past the log's: its replay fails.
            "UPDATE event_checkpoints SET replay = json_set(replay, '$.journal', 1000000) \
             WHERE seq = ?1",
            "UPDATE event_checkpoints SET replay = '{}' WHERE seq = ?1",
        ] {
            for at in [newest as u64 + 3, newest as u64] {
                let split = all.iter().position(|e| seq_of(e) == at).unwrap() + 1;
                let cursor = &all[split - 1].cursor;
                let after = all[split..].iter().map(Event::value).collect::<Vec<_>>();
                conn.execute(
                    "UPDATE event_checkpoints SET replay = ?2 WHERE seq = ?1",
                    params![newest, good],
                )
                .unwrap();
                conn.execute(spoil, [newest]).unwrap();
                assert_ne!(text(newest), good);
                let bytes = std::fs::read(f.path()).unwrap();
                let mut read = f.reader(Some(cursor));
                assert_eq!(drain(&mut read), after, "{spoil} at {at}");
                assert_eq!(read.replayed(), at, "{spoil} at {at}: from the start");
                let why = read.take_passed_over().unwrap_or_default();
                assert!(
                    why.starts_with(&format!("the state saved at record {newest} didn't ")),
                    "{spoil} at {at}: {why}"
                );
                assert_eq!(
                    std::fs::read(f.path()).unwrap(),
                    bytes,
                    "{spoil} at {at}: a reading reader writes nothing"
                );
                // Save points every 7 records: the spoiled state's record
                // isn't one, and it is replaced all the same.
                let mut saving =
                    Reader::open_with(&f.path(), GRAPH, Some(cursor), Checkpoints::save().every(7))
                        .unwrap();
                assert_eq!(drain(&mut saving), after, "{spoil} at {at}");
                assert_eq!(saving.take_save_failure(), None);
                assert_eq!(text(newest), good, "{spoil} at {at}: replaced");
                let mut resumed = f.reader(Some(cursor));
                assert!(resumed.replayed() <= 3, "{spoil} at {at}");
                assert_eq!(drain(&mut resumed), after, "{spoil} at {at}");
            }
        }
    }

    /// A reader that started from a wrong but readable saved state, whose
    /// replay doesn't fail, never overwrites a good state saved further on.
    #[test]
    fn a_reader_from_a_wrong_saved_state_keeps_the_good_ones_after_it() {
        let f = Fixture::new();
        let mut store = f.store();
        for n in 0..35 {
            store
                .execute(&claim("a", &format!("file-{n}"), None))
                .unwrap();
        }
        drop(store);
        let all = saved_events(&f, 10);
        let rows = checkpoint_rows(&f);
        let (first, later) = (rows[0].1, rows[1].1);
        let conn = Connection::open(f.path()).unwrap();
        let texts = || -> Vec<(i64, String)> {
            let mut stmt = conn
                .prepare("SELECT seq, replay FROM event_checkpoints WHERE seq > ?1 ORDER BY seq")
                .unwrap();
            stmt.query_map([first], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let good = texts();
        assert!(good.iter().any(|(seq, _)| *seq == later));
        // A node no lease names: wrong, but nothing fails to replay.
        conn.execute(
            "UPDATE event_checkpoints SET replay = json_set(replay, '$.nodes', \
             json('{\".mdkg/work/stray.md\": \".mdkg/work#stray\"}')) WHERE seq = ?1",
            [first],
        )
        .unwrap();
        let seq_of = |e: &Event| -> i64 { e.cursor.split('.').nth(3).unwrap().parse().unwrap() };
        let between = all.iter().find(|e| seq_of(e) == first + 5).unwrap();
        let mut saving = Reader::open_with(
            &f.path(),
            GRAPH,
            Some(&between.cursor),
            Checkpoints::save().every(10),
        )
        .unwrap();
        assert_eq!(saving.replayed(), 5, "it started from the wrong state");
        while saving.poll(4).unwrap().more {}
        assert_eq!(saving.take_save_failure(), None);
        assert_eq!(texts(), good, "the good saves after it are unchanged");
    }

    #[test]
    fn cursors_reject_malformed_foreign_generation_past_head_and_forked_hash() {
        let f = Fixture::new();
        let good = head(&f.path()).unwrap();
        let parsed = Cursor::parse(&good).unwrap();
        for bad in [
            "",
            "start.",
            "c1.abc.0.1.abcdef0123456789",
            "c1.12345678901234567890123456789012.0.0.abcdef0123456789",
        ] {
            assert!(matches!(
                Reader::open(&f.path(), GRAPH, Some(bad)),
                Err(ReadError::Cursor {
                    problem: CursorProblem::Bad,
                    ..
                })
            ));
        }
        let mutations = [
            (
                Cursor {
                    store: format!(
                        "{}{}",
                        &parsed.store[..8],
                        if parsed.store[8..] == "a".repeat(24) {
                            "b".repeat(24)
                        } else {
                            "a".repeat(24)
                        }
                    ),
                    ..parsed.clone()
                },
                CursorProblem::Foreign,
            ),
            (
                Cursor {
                    generation: parsed.generation + 1,
                    ..parsed.clone()
                },
                CursorProblem::Reset,
            ),
            (
                Cursor {
                    seq: parsed.seq + 1,
                    ..parsed.clone()
                },
                CursorProblem::Reset,
            ),
            (
                Cursor {
                    hash: if parsed.hash == "a".repeat(16) {
                        "b".repeat(16)
                    } else {
                        "a".repeat(16)
                    },
                    ..parsed.clone()
                },
                CursorProblem::Reset,
            ),
        ];
        for (cursor, expected) in mutations {
            match Reader::open(&f.path(), GRAPH, Some(&cursor.encode())) {
                Err(ReadError::Cursor { problem, head }) => {
                    assert_eq!(problem, expected);
                    assert_eq!(head, good);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn restore_and_manual_copy_over_invalidate_open_followers_and_resume() {
        for native in [false, true] {
            let f = Fixture::new();
            let backup = crate::snapshot(&f.path(), "before-events").unwrap();
            let cursor = {
                let mut store = f.store();
                store.execute(&claim("a", "later", None)).unwrap();
                head(&f.path()).unwrap()
            };
            let mut follower = f.reader(Some(&cursor));
            if native {
                crate::restore(&f.path(), &backup).unwrap();
            } else {
                std::fs::copy(&backup, f.path()).unwrap();
            }
            assert!(matches!(
                follower.poll(10),
                Err(ReadError::Cursor {
                    problem: CursorProblem::Reset,
                    ..
                })
            ));
            assert!(matches!(
                Reader::open(&f.path(), GRAPH, Some(&cursor)),
                Err(ReadError::Cursor {
                    problem: CursorProblem::Reset,
                    ..
                })
            ));
        }
    }

    #[test]
    fn imports_with_local_journal_numbers_never_become_native_change_events() {
        let f = Fixture::new();
        let mut store = f.store();
        store.execute(&claim("a", "local", None)).unwrap();
        let records = [
            log::Imported {
                ts_ms: 1,
                actor: "elsewhere".into(),
                kind: "lease.claim".into(),
                subject: vec!["lease:lease-1".into()],
                body: serde_json::from_value(json!({"journal":1,"command":{"op":"anything"}}))
                    .unwrap(),
            },
            log::Imported {
                ts_ms: 2,
                actor: "elsewhere".into(),
                kind: "room.create".into(),
                subject: vec!["room:elsewhere".into()],
                body: serde_json::from_value(json!({"room":"elsewhere"})).unwrap(),
            },
        ];
        store.import_records("import", &records).unwrap();
        store.execute(&claim("a", "after-import", None)).unwrap();
        let events = f.events();
        let imported: Vec<_> = events
            .iter()
            .filter(|e| e.data["imported"] == true)
            .collect();
        assert_eq!(imported.len(), 2);
        assert!(imported.iter().all(|e| e.kind == "mdkg.record.appended"));
        assert_eq!(events.last().unwrap().kind, "mdkg.lease.claimed");
        let mut resumed = f.reader(Some(&imported[0].cursor));
        let page = resumed.poll(20).unwrap();
        assert_eq!(page.events[0].data["imported"], true);
        assert_eq!(page.events[1].kind, "mdkg.lease.claimed");
    }

    #[test]
    fn historical_node_proof_is_required_and_paths_are_canonical() {
        let f = Fixture::new();
        let mut store = f.store();
        let leaf = Scope::new(".mdkg/work/task.md");
        store
            .execute(&Command::SetWork {
                leaf: leaf.clone(),
                status: Some("review".into()),
                changeset: None,
                actor: "a".into(),
                now: 0,
            })
            .unwrap();
        let mut command = claim("a", leaf.as_str(), None);
        if let Command::Claim { node, .. } = &mut command {
            *node = Some(format!(".mdkg/work#{NODE}"));
        }
        store.execute(&command).unwrap();
        store
            .execute(&Command::SetWork {
                leaf: leaf.clone(),
                status: Some("blocked".into()),
                changeset: None,
                actor: "a".into(),
                now: 1,
            })
            .unwrap();
        store
            .execute(&Command::SetWork {
                leaf,
                status: Some("blocked".into()),
                changeset: None,
                actor: "a".into(),
                now: 2,
            })
            .unwrap();
        let events = f.events();
        assert_eq!(events[1].kind, "mdkg.record.appended");
        assert_eq!(events[3].kind, "mdkg.node.status_changed");
        assert_eq!(
            events[3].data["node"],
            format!("/v1/graphs/{GRAPH}/nodes/{NODE}")
        );
        assert_eq!(events[4].kind, "mdkg.record.appended");
        assert_eq!(path("actors", "human:peer"), "/v1/actors/human%3Apeer");
        assert_eq!(
            path("messages", "colon:slash/%"),
            "/v1/messages/colon%3Aslash%2F%25"
        );
    }

    #[test]
    fn reads_do_not_append_records_or_change_bodies() {
        let f = Fixture::new();
        let mut store = f.store();
        store.send(&sent("read-only")).unwrap();
        let before = store.log_head().unwrap();
        let mut r = f.reader(Some("start"));
        r.poll(100).unwrap();
        head(&f.path()).unwrap();
        store.coordinator_with_cursor().unwrap();
        let inbox = store
            .inbox(&mail::InboxQuery {
                mailboxes: vec!["b".into()],
                now_ms: 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(head(&f.path()).unwrap(), inbox.event_cursor);
        assert_eq!(before, store.log_head().unwrap());
        assert!(store.message("read-only", 1).unwrap().parts.is_some());
    }
    #[test]
    fn list_then_watch_has_no_gap_or_overlap_under_varied_writer_interleavings() {
        for seed in 1_u64..=16 {
            let f = Fixture::new();
            let path = f.path();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let start = barrier.clone();
            let writer = std::thread::spawn(move || {
                let mut store = Store::open_with(&path, 1000, Upgrade::Refuse).unwrap();
                start.wait();
                let mut random = seed;
                for n in 0..8 {
                    random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                    for _ in 0..random % 11 {
                        std::thread::yield_now();
                    }
                    store.send(&sent(&format!("concurrent-{n}"))).unwrap();
                }
            });
            let mut store = f.store();
            barrier.wait();
            for _ in 0..seed % 7 {
                std::thread::yield_now();
            }
            let query = mail::InboxQuery {
                mailboxes: vec!["b".into()],
                all: true,
                now_ms: 1,
                ..Default::default()
            };
            let listed = store.inbox(&query).unwrap();
            writer.join().unwrap();
            let mut stream = f.reader(Some(&listed.event_cursor));
            let page = stream.poll(100).unwrap();
            assert!(!page.more);
            let mut ids: BTreeSet<_> = listed
                .messages
                .iter()
                .map(|m| m.message_id.clone())
                .collect();
            for event in page.events {
                if event.kind == "mdkg.message.sent" {
                    assert!(
                        ids.insert(event.data["message"]["messageId"].as_str().unwrap().into()),
                        "duplicate across list/stream seed {seed}"
                    );
                }
            }
            let fresh = store.inbox(&query).unwrap();
            assert_eq!(
                ids,
                fresh
                    .messages
                    .iter()
                    .map(|m| m.message_id.clone())
                    .collect(),
                "gap in seed {seed}"
            );
            assert_eq!(ids.len(), 8);
        }
    }

    #[test]
    fn changesets_expiry_reconciliation_and_unknown_records_have_historical_payloads() {
        let f = Fixture::new();
        let mut store = f.store();
        let leaf = Scope::new(".mdkg/work/task.md");
        store
            .execute(&Command::Register {
                leaf: leaf.clone(),
                content: "before".into(),
            })
            .unwrap();
        let mut command = claim("a", leaf.as_str(), None);
        if let Command::Claim { node, .. } = &mut command {
            *node = Some(format!(".mdkg/work#{NODE}"));
        }
        let lease = id(store.execute(&command).unwrap());
        let committed = store
            .execute(&Command::Commit {
                owner: "a".into(),
                lease,
                changes: BTreeMap::from([(leaf.clone(), Some("after".into()))]),
                source: None,
                now: 1,
                landed: false,
            })
            .unwrap();
        let cs = match committed {
            Outcome::Committed { changeset } => changeset,
            other => panic!("{other:?}"),
        };
        let generation = store.coordinator().unwrap().generation();
        store
            .execute(&Command::ObserveMain {
                observation: mdkg_coord::Observation {
                    read_generation: generation,
                    leaves: BTreeMap::from([(leaf.clone(), "after".into())]),
                    merged: BTreeSet::new(),
                    prefix: None,
                },
            })
            .unwrap();
        let abandoned_lease = id(store.execute(&claim("a", "abandon", None)).unwrap());
        let abandoned = store
            .execute(&Command::Commit {
                owner: "a".into(),
                lease: abandoned_lease,
                changes: BTreeMap::from([(Scope::new("abandon"), Some("other".into()))]),
                source: None,
                now: 2,
                landed: false,
            })
            .unwrap();
        if let Outcome::Committed { changeset } = abandoned {
            store.execute(&Command::Abandon { changeset }).unwrap();
        } else {
            panic!("{abandoned:?}");
        }
        store.execute(&claim("a", "expires", None)).unwrap();
        store.execute(&Command::ExpireDue { now: 1000 }).unwrap();
        let state = store.coordinator().unwrap();
        let mut offline = mdkg_coord::Agent::new("offline", &state);
        offline.disconnect(&state);
        offline
            .claim_offline(&Scope::new("reconcile"), 1001, 1000)
            .unwrap();
        for lease in offline.provisional() {
            store
                .execute(&Command::Reconcile {
                    lease: Box::new(lease.clone()),
                    now: 1002,
                })
                .unwrap();
        }
        log::append(
            &store.conn,
            "future",
            "future.operation",
            vec![],
            serde_json::Map::new(),
        )
        .unwrap();
        let events = f.events();
        let committed = events
            .iter()
            .find(|e| {
                e.kind == "mdkg.changeset.committed" && e.data["changeset"]["id"] == cs.to_string()
            })
            .unwrap();
        assert_eq!(committed.data["changeset"]["state"], "sequenced");
        assert_eq!(committed.data["changeset"]["files"], json!([leaf.as_str()]));
        assert_eq!(
            committed.data["nodes"],
            json!([format!("/v1/graphs/{GRAPH}/nodes/{NODE}")])
        );
        let main = events
            .iter()
            .find(|e| e.kind == "mdkg.main.observed")
            .unwrap();
        assert!(main.data["commit"].is_null());
        assert_eq!(
            main.data["settled"],
            json!([path("changesets", &cs.to_string())])
        );
        let abandoned = events
            .iter()
            .find(|e| e.kind == "mdkg.changeset.abandoned")
            .unwrap();
        assert_eq!(abandoned.data["changesets"][0]["state"], "abandoned");
        let expired = events
            .iter()
            .find(|e| e.kind == "mdkg.lease.expired")
            .unwrap();
        assert!(
            expired.data["leases"]
                .as_array()
                .unwrap()
                .iter()
                .all(|l| l["status"] == "expired")
        );
        let reconciled = events
            .iter()
            .find(|e| e.kind == "mdkg.lease.reconciled")
            .unwrap();
        assert_eq!(reconciled.data["lease"]["status"], "active");
        assert_eq!(events.last().unwrap().kind, "mdkg.record.appended");
        assert_eq!(events.last().unwrap().data["kind"], "future.operation");
    }

    #[test]
    fn restoring_the_identical_anchor_still_changes_the_generation() {
        let f = Fixture::new();
        let cursor = head(&f.path()).unwrap();
        let backup = crate::snapshot(&f.path(), "same-anchor").unwrap();
        let mut follower = f.reader(Some(&cursor));
        crate::restore(&f.path(), &backup).unwrap();
        assert!(matches!(
            follower.poll(10),
            Err(ReadError::Cursor {
                problem: CursorProblem::Reset,
                ..
            })
        ));
        let after = Cursor::parse(&head(&f.path()).unwrap()).unwrap();
        let before = Cursor::parse(&cursor).unwrap();
        assert_eq!(after.seq, before.seq);
        assert_eq!(after.hash, before.hash);
        assert_ne!(after.generation, before.generation);
    }
    #[test]
    fn channels_which_predate_the_log_keep_membership_opaque_but_messages_complete() {
        let f = Fixture::new();
        let mut store = f.store();
        store
            .conn
            .execute(
                "INSERT INTO msg_rooms(name,created_by,created_ms) VALUES ('old','a',0)",
                [],
            )
            .unwrap();
        for member in ["a", "b"] {
            store.conn.execute("INSERT INTO msg_members(room,mailbox,added_by,added_ms) VALUES ('old',?1,'a',0)",[member]).unwrap();
        }
        store
            .room_join("old", &["c".into()], "a", &["a".into()], 1)
            .unwrap();
        let mut out = sent("old-channel-message");
        out.to = mail::To::Room("old".into());
        store.send(&out).unwrap();
        let events = f.events();
        assert_eq!(events[1].kind, "mdkg.record.appended");
        assert_eq!(events[1].data["kind"], "room.join");
        assert!(events[1].subjects.contains(&path("channels", "old")));
        assert_eq!(events[2].kind, "mdkg.message.sent");
        assert_eq!(events[2].data["message"]["to"], json!(["b", "c"]));
    }
    #[test]
    fn a_reused_claim_key_keeps_the_effective_leases_node_identity() {
        let f = Fixture::new();
        let mut store = f.store();
        let leaf = Scope::new(".mdkg/work/task.md");
        let mut original = claim("a", leaf.as_str(), Some("claim-once"));
        if let Command::Claim { node, .. } = &mut original {
            *node = Some(format!(".mdkg/work#{NODE}"));
        }
        let first = store.execute(&original).unwrap();
        let mut attempted = original.clone();
        if let Command::Claim { node, .. } = &mut attempted {
            *node = Some(".mdkg/work#task-0192f3a4-0000-7000-8000-00000000c102".into());
        }
        assert_eq!(
            store.execute(&attempted).unwrap(),
            first,
            "key returns the original effective lease"
        );
        store
            .execute(&Command::SetWork {
                leaf,
                status: Some("review".into()),
                changeset: None,
                actor: "a".into(),
                now: 1,
            })
            .unwrap();
        let events = f.events();
        assert_eq!(events[2].kind, "mdkg.record.appended");
        let event = events.last().unwrap();
        assert_eq!(event.kind, "mdkg.node.status_changed");
        assert_eq!(
            event.data["node"],
            format!("/v1/graphs/{GRAPH}/nodes/{NODE}")
        );
    }

    #[test]
    fn an_effective_node_less_reconciliation_clears_stale_node_proof() {
        let f = Fixture::new();
        let mut store = f.store();
        let leaf = Scope::new(".mdkg/work/task.md");
        let mut original = claim("a", leaf.as_str(), None);
        if let Command::Claim { node, .. } = &mut original {
            *node = Some(format!(".mdkg/work#{NODE}"));
        }
        let lease = id(store.execute(&original).unwrap());
        store
            .execute(&Command::Release {
                owner: "a".into(),
                lease,
                now: 1,
            })
            .unwrap();
        let state = store.coordinator().unwrap();
        let mut offline = mdkg_coord::Agent::new("a", &state);
        offline.disconnect(&state);
        offline.claim_offline(&leaf, 2, 1000).unwrap();
        for lease in offline.provisional() {
            assert!(lease.node.is_none());
            assert!(matches!(
                store
                    .execute(&Command::Reconcile {
                        lease: Box::new(lease.clone()),
                        now: 3
                    })
                    .unwrap(),
                Outcome::Reconciled {
                    status: Status::Active,
                    ..
                }
            ));
        }
        store
            .execute(&Command::SetWork {
                leaf,
                status: Some("review".into()),
                changeset: None,
                actor: "a".into(),
                now: 4,
            })
            .unwrap();
        let events = f.events();
        let event = events.last().unwrap();
        assert_eq!(event.kind, "mdkg.record.appended");
        assert_eq!(event.data["kind"], "work.status");
        assert!(event.data.get("node").is_none());
    }

    #[test]
    fn a_resealed_link_with_the_same_short_prefix_fails_full_chain_validation() {
        let f = Fixture::new();
        let mut store = f.store();
        let before = head(&f.path()).unwrap();
        store.execute(&claim("a", "file", None)).unwrap();
        let text: String = store
            .conn
            .query_row("SELECT record FROM log WHERE seq=2", [], |r| r.get(0))
            .unwrap();
        let (mut record, _) = Record::parse(&text).unwrap();
        let previous = record.prev.as_ref().unwrap();
        let mut forged = previous.clone();
        let last = forged.pop().unwrap();
        forged.push(if last == '0' { '1' } else { '0' });
        assert_eq!(short_hash(previous).unwrap(), short_hash(&forged).unwrap());
        assert_ne!(previous, &forged);
        record.prev = Some(forged);
        let (text, hash) = record.seal().unwrap();
        store
            .conn
            .execute(
                "UPDATE log SET hash=?1,record=?2 WHERE seq=2",
                params![hash, text],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE meta SET value=?1 WHERE key='log_head'",
                [format!("2 {hash}")],
            )
            .unwrap();
        assert!(store.verify_log().is_err());
        let mut replay = f.reader(Some("start"));
        assert!(matches!(replay.poll(10), Err(ReadError::Store(_))));
        let mut resumed = f.reader(Some(&before));
        assert!(matches!(resumed.poll(10), Err(ReadError::Store(_))));
        assert!(matches!(
            Reader::open(&f.path(), GRAPH, None),
            Err(ReadError::Store(_))
        ));
    }

    /// A store journaled by builds from before its log, then upgraded into
    /// the chain and migrated: its first entry is an
    /// `observe_main` whose report lists leaves in the order scopes had
    /// before 0.7 compared them by their lowercase form. `old_report` is
    /// that entry's report as an older build recorded it.
    fn migrated(old_report: Value) -> Fixture {
        let f = Fixture::new();
        let mut store = f.store();
        let observation = mdkg_coord::Observation {
            read_generation: 0,
            leaves: [
                (Scope::new(".mdkg/README.md"), "sha256:aa".to_string()),
                (Scope::new(".mdkg/config.json"), "sha256:bb".to_string()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let observed = store
            .execute(&Command::ObserveMain { observation })
            .unwrap();
        assert_eq!(
            serde_json::to_value(&observed).unwrap()["report"]["external"],
            json!([".mdkg/config.json", ".mdkg/README.md"]),
            "today's order is case-blind"
        );
        store.execute(&claim("a", "w/one", None)).unwrap();
        drop(store);
        let conn = Connection::open(f.path()).unwrap();
        conn.execute(
            "UPDATE journal SET outcome = ?1 WHERE seq = 1",
            [json!({"result": "observed", "report": old_report}).to_string()],
        )
        .unwrap();
        // Back to a store from before the log (schema "2").
        conn.execute_batch(
            "DROP TABLE log; DELETE FROM meta WHERE key IN ('log_head', 'last_checkpoint');
             UPDATE meta SET value = '2' WHERE key = 'schema';",
        )
        .unwrap();
        drop(conn);
        let mut store = f.store();
        store.execute(&claim("b", "w/two", None)).unwrap();
        store.send(&sent("after-genesis")).unwrap();
        // What `migrate` imports: a marker, then legacy records.
        let legacy = log::Imported {
            ts_ms: 1,
            actor: "mdkg".into(),
            kind: "legacy.event".into(),
            subject: vec![],
            body: serde_json::from_value(json!({"migrate_digest": "sha256:cc"})).unwrap(),
        };
        store.import_records("plan", &[legacy]).unwrap();
        store.execute(&claim("c", "w/three", None)).unwrap();
        f
    }

    fn kinds(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|e| match e.kind.as_str() {
                "mdkg.record.appended" => format!("record:{}", e.data["kind"].as_str().unwrap()),
                other => other.to_string(),
            })
            .collect()
    }

    #[test]
    fn a_migrated_store_replays_from_its_first_entry() {
        // The order a build from before 0.7 recorded: byte order.
        let f = migrated(json!({
            "committed": [], "conflicted": [],
            "external": [".mdkg/README.md", ".mdkg/config.json"],
        }));
        let events = f.events();
        assert_eq!(
            kinds(&events),
            [
                "record:log.genesis",
                "mdkg.lease.claimed",
                "mdkg.message.sent",
                "record:log.import",
                "record:legacy.event",
                "mdkg.lease.claimed",
            ]
        );
        assert_eq!(events[4].data["imported"], true);
        assert!(events.iter().all(|e| e.data.get("opaque").is_none()));
        // The lease taken before the log is part of the state replayed.
        assert_eq!(events[5].data["lease"]["id"], json!("lease-2"));
        // A resumed reader replays the same span to reach its cursor.
        let mut resumed = f.reader(Some(&events[0].cursor));
        assert_eq!(
            kinds(&resumed.poll(20).unwrap().events),
            kinds(&events)[1..]
        );
    }

    #[test]
    fn a_pre_log_journal_that_diverges_leaves_coordinator_records_plain() {
        // A difference beyond order: the state that span reaches can't be
        // trusted, so no lease state is derived from it, and mail still is.
        let f = migrated(json!({
            "committed": [], "conflicted": [], "external": [".mdkg/README.md"],
        }));
        let events = f.events();
        assert_eq!(
            kinds(&events),
            [
                "record:log.genesis",
                "record:lease.claim",
                "mdkg.message.sent",
                "record:log.import",
                "record:legacy.event",
                "record:lease.claim",
            ]
        );
        assert!(events[1].subjects.iter().any(|s| s.contains("/leases/")));
        assert_eq!(events[1].data["refused"], false);
        // The genesis says where replay stopped; every coordinator record
        // after it says it has no derived state; others carry no mark.
        assert_eq!(events[0].data["opaque"], true);
        assert_eq!(events[0].data["diverged_at"], 1);
        for i in [1, 5] {
            assert_eq!(events[i].data["opaque"], true, "{i}");
        }
        for i in [2, 3, 4] {
            assert!(events[i].data.get("opaque").is_none(), "{i}");
        }
        // A reader resuming past the genesis marks the same records: the
        // mark comes from replaying the span, not from streaming it.
        for at in [0, 2] {
            let mut resumed = f.reader(Some(&events[at].cursor));
            let rest = resumed.poll(20).unwrap().events;
            assert_eq!(kinds(&rest), kinds(&events)[at + 1..], "{at}");
            for (e, full) in rest.iter().zip(&events[at + 1..]) {
                assert_eq!(e.data, full.data, "{at}");
            }
        }
    }

    #[test]
    fn a_divergence_after_genesis_is_still_an_error() {
        let f = Fixture::new();
        let mut store = f.store();
        store.execute(&claim("a", "w/one", None)).unwrap();
        store.execute(&claim("b", "w/one", None)).unwrap();
        drop(store);
        // The second claim was refused; a journal that says it wasn't no
        // longer replays, and the record still holds the refusal.
        let conn = Connection::open(f.path()).unwrap();
        let lease: String = conn
            .query_row("SELECT outcome FROM journal WHERE seq = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute("UPDATE journal SET outcome = ?1 WHERE seq = 2", [lease])
            .unwrap();
        drop(conn);
        let mut r = f.reader(Some("start"));
        assert!(matches!(
            r.poll(20),
            Err(ReadError::Store(StoreError::ReplayDiverged(2)))
        ));
    }

    #[test]
    fn per_grant_expire_emits_single_lease_and_legacy_expire_due_stays_compatible() {
        let f = Fixture::new();
        let mut store = f.store();
        let claim_at = |owner: &str, scope: &str, now: u64| Command::Claim {
            owner: owner.into(),
            scope: Scope::new(scope),
            mode: Mode::Exclusive,
            now,
            request: None,
            node: None,
            branch: None,
        };
        let l1 = id(store.execute(&claim_at("a", "p1", 0)).expect("claim l1"));
        let l2 = id(store.execute(&claim_at("b", "p2", 0)).expect("claim l2"));
        let l3 = id(store.execute(&claim_at("c", "p3", 0)).expect("claim l3"));
        let l4 = id(store.execute(&claim_at("d", "p4", 0)).expect("claim l4"));
        let l5 = id(store.execute(&claim_at("e", "p5", 1500)).expect("claim l5"));

        store
            .execute(&Command::Expire {
                lease: l1.clone(),
                now: 2000,
            })
            .expect("expire l1");
        store
            .execute(&Command::Expire {
                lease: l2.clone(),
                now: 2000,
            })
            .expect("expire l2");
        // Legacy batched ExpireDue remains 1 record -> 1 event (no fan-out).
        store
            .execute(&Command::ExpireDue { now: 2000 })
            .expect("expire_due");

        let events = f.events();
        assert_eq!(
            events.len(),
            store.log_head().expect("log head").0 as usize,
            "1:1 log.seq <-> Cursor invariant preserved"
        );
        for (idx, event) in events.iter().enumerate() {
            assert_eq!(
                Cursor::parse(&event.cursor).expect("cursor").seq,
                idx as u64 + 1
            );
        }

        let expired: Vec<_> = events
            .iter()
            .filter(|e| e.kind == "mdkg.lease.expired")
            .collect();
        assert_eq!(expired.len(), 3, "{expired:?}");

        // First two are per-grant Command::Expire with singleton data.leases ([record]).
        for (ev, (lease_id, owner, scope)) in expired[..2]
            .iter()
            .zip([(&l1, "a", "p1"), (&l2, "b", "p2")])
        {
            assert!(ev.data.get("lease").is_none(), "{ev:?}");
            let single = ev.data["leases"]
                .as_array()
                .expect("per-grant leases singleton");
            assert_eq!(single.len(), 1, "{ev:?}");
            assert_eq!(single[0]["id"], lease_id.to_string());
            assert_eq!(single[0]["owner"], owner);
            assert_eq!(single[0]["scope"], scope);
            assert_eq!(single[0]["status"], "expired");
            assert!(ev.subjects.contains(&path("leases", &lease_id.to_string())));
            assert!(ev.subjects.contains(&path("agents", owner)));
        }

        // Third is legacy Command::ExpireDue with data.leases (2 expired leases, not l5).
        let legacy = expired[2];
        assert!(legacy.data.get("lease").is_none(), "{legacy:?}");
        let batch = legacy.data["leases"]
            .as_array()
            .expect("legacy leases array");
        let batch_ids: Vec<&str> = batch
            .iter()
            .map(|v| {
                assert_eq!(v["status"], "expired");
                v["id"].as_str().expect("batch lease id")
            })
            .collect();
        assert_eq!(batch_ids, vec![l3.0.as_str(), l4.0.as_str()]);
        assert!(!batch_ids.contains(&l5.0.as_str()));
    }

    #[test]
    fn lease_event_negative_cases_emit_no_spurious_or_duplicate_transitions() {
        let f = Fixture::new();
        let mut store = f.store();
        let l1 = id(store
            .execute(&claim("a", "s1", Some("req-1")))
            .expect("claim l1"));
        // Negative 2: idempotent repeat claim emits 0 duplicate claimed events.
        let repeat = id(store
            .execute(&claim("a", "s1", Some("req-1")))
            .expect("repeat claim"));
        assert_eq!(repeat, l1);
        // Negative 1: refused claim emits refused, 0 claimed.
        assert!(matches!(
            store
                .execute(&claim("b", "s1", None))
                .expect("refused claim"),
            Outcome::Refused {
                error: mdkg_coord::Error::Held(_)
            }
        ));
        // Negative 3a: session-held heartbeat emits 0 renewed events.
        let held = id(store
            .execute(&claim("a", "s-held", None))
            .expect("claim held"));
        store
            .execute(&Command::Hold {
                owner: "a".into(),
                lease: held.clone(),
                session: "run-1".into(),
            })
            .expect("hold");
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease: held.clone(),
                now: 500,
            })
            .expect("held heartbeat");
        // Negative 3b: failed renewals (wrong owner, past deadline, unknown lease) emit 0 renewed.
        store
            .execute(&Command::Heartbeat {
                owner: "b".into(),
                lease: l1.clone(),
                now: 100,
            })
            .expect("wrong owner heartbeat");
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease: l1.clone(),
                now: 2000,
            })
            .expect("past deadline heartbeat");
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease: LeaseId("lease-999".into()),
                now: 100,
            })
            .expect("unknown lease heartbeat");
        // Negative 4: failed and repeated release emit 0 duplicate released events.
        store
            .execute(&Command::Release {
                owner: "b".into(),
                lease: l1.clone(),
                now: 100,
            })
            .expect("wrong owner release");
        store
            .execute(&Command::Release {
                owner: "a".into(),
                lease: l1.clone(),
                now: 100,
            })
            .expect("release l1");
        store
            .execute(&Command::Release {
                owner: "a".into(),
                lease: l1.clone(),
                now: 101,
            })
            .expect("repeat release");
        // Failed renew on already-released lease emits 0 renewed.
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease: l1,
                now: 102,
            })
            .expect("released heartbeat");
        // Negative 5: repeated expire emits 0 duplicate expired events.
        let exp = id(store
            .execute(&claim("a", "s-exp", None))
            .expect("claim exp"));
        store
            .execute(&Command::Expire {
                lease: exp.clone(),
                now: 2000,
            })
            .expect("expire exp");
        store
            .execute(&Command::Expire {
                lease: exp.clone(),
                now: 2001,
            })
            .expect("repeat expire");

        let events = f.events();
        let count = |kind: &str| events.iter().filter(|e| e.kind == kind).count();
        assert_eq!(count("mdkg.lease.claimed"), 3, "l1, held, exp only");
        assert_eq!(count("mdkg.lease.refused"), 1);
        assert_eq!(count("mdkg.lease.held_by_session"), 1);
        assert_eq!(count("mdkg.lease.renewed"), 0);
        assert_eq!(count("mdkg.lease.released"), 1);
        assert_eq!(count("mdkg.lease.expired"), 1);
    }
}
