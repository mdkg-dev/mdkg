//! Each running `agents up` names itself: a UUIDv7 supervisor id, minted
//! at start and kept across a re-exec, and a record of the agents it runs
//! and the state of each (API v1 A7). The record is
//! `<run dir>/supervisors/<id>.json`, replaced whole on each change, and
//! the supervisor holds a lock on `<id>.lock` beside it for as long as it
//! runs: a record whose lock can be taken belongs to a supervisor that's
//! gone (`stale`), whatever the record says. Readers never write either.
//!
//! One exception: an exec closes the lock, as it closes every descriptor
//! std opens, and the new image takes it again only when it registers. In
//! that window the record's process is still alive, with the start time
//! the record holds, since an exec keeps both; such a record is live too.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use mdkg_session::RunError;
use mdkg_session::builds::Build;
use mdkg_session::seam::{
    classify::Starts as StartComparison,
    procs::{ProcessStart, StartToken},
};

const SCHEMA: &str = "mdkg.run.supervisor.v1";
/// A record's size limit: room for thousands of long agent names, so a
/// valid supervisor's record is never discarded as too large.
const CAP: u64 = 1024 * 1024;

/// Carries this supervisor's id and the agents it stopped across a
/// re-exec, bound to its pid as the exec token is.
pub const ENV: &str = "MDKG_SUPERVISOR";

/// One agent's state in its supervisor (A7's values a supervisor knows;
/// `draining` is a stop request the supervisor hasn't acted on yet, and
/// `paused` the loop guard's, both read from elsewhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Waiting for mail.
    Idle,
    /// A turn is running.
    Running,
    /// Drained by `agents stop`: it admits no more turns.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub schema: String,
    pub supervisor_id: String,
    pub pid: u32,
    /// The process's start time as `ps` prints it, which an exec keeps, so
    /// a reused pid never passes for this supervisor. Older records lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_started_at: Option<String>,
    /// Boot and native process start, when available at registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start_token: Option<StartToken>,
    /// When the supervisor started, in ms since the epoch; a re-exec keeps it.
    pub started_ms: u64,
    /// The build compiled into this process image, never a re-read of the
    /// executable on disk.
    pub build: Option<Build>,
    /// When this process image registered, in ms since the epoch: its
    /// start, or its latest re-exec onto a replaced binary. The pid, its
    /// start time and `started_ms` all survive an exec, so this is what
    /// says how long `build` has been running. Older records lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_since_ms: Option<u64>,
    pub agents: BTreeMap<String, AgentState>,
    /// Whether this supervisor's build starts turns with the policy's
    /// environment (0.7.2 and later): it re-execs at a turn boundary when
    /// the config changes, so its agents run with the configured mode. A
    /// live record without it is an older build's, whose turns inherit the
    /// launcher's whole environment.
    #[serde(default)]
    pub env_tracked: bool,
    /// Set once when this supervisor finds the coordinator store at a
    /// newer build's versions than it reads: what it found, for `agents
    /// status`. Its mail looks are then CLI reads at the doorbell's safety
    /// poll, until it restarts on a build that reads the store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_newer: Option<String>,
    /// This process's child starts and wakes (`mdkg.run.supervisor_counts.v1`),
    /// refreshed with every write and at least every 30 s while `agents up`
    /// runs. Older builds' records lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<Counts>,
    /// How this supervisor's start waited for a graph writer mid-commit,
    /// for `agents status`: absent when its start found the graph
    /// checkout writable at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_wait: Option<SyncWait>,
    /// This process image's incarnation, as its lifecycle events name it.
    /// Older builds' records lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    /// The holder this supervisor holds the room-supervisor lease as
    /// ([`lease_holder`]), once it has recorded it ([`Registered::hold_room`]):
    /// the evidence [`holder_gone`] needs to tie that lease to this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_holder: Option<String>,
}

/// A supervisor start that found the graph checkout frozen by a graph
/// writer mid-commit, and how the wait ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SyncWait {
    /// Whole seconds it waited.
    pub waited_s: u64,
    /// `waited`: the writer finished and the supervisor started.
    /// `failed`: the checkout was still frozen at the bound
    /// (`coordination.agents.sync_lock_wait_s`), and the supervisor ended.
    pub outcome: SyncOutcome,
    /// The freeze's diagnostic code, with `failed` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SyncOutcome {
    Waited,
    Failed,
}

pub const COUNTS_SCHEMA: &str = "mdkg.run.supervisor_counts.v1";

/// A supervisor's counters since its process began (a re-exec starts them
/// again, with a new `since_ms`). Counting reads atomics only: it starts
/// nothing and polls nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Counts {
    pub schema: String,
    /// When counting began, in ms since the epoch: this process's image.
    pub since_ms: u64,
    /// When these counts were taken, in ms since the epoch.
    pub at_ms: u64,
    pub spawns: Spawns,
    pub wakes: Wakes,
}

/// Child processes started, by kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Spawns {
    /// Harness processes: each turn's harness (`claude`, `codex`,
    /// `opencode`, or a launch wrapper), each login or version check
    /// (`claude auth status`, `codex login status`, `--version`), and each
    /// OpenCode process its preflight starts (version check, private
    /// server, API calls).
    pub harness: Starts,
    /// mdkg CLI calls (a program named `mdkg` or `mdkg-*`).
    pub mdkg_cli: Starts,
    pub git: Starts,
}

/// Attempts to start a child, and how many started or failed to start.
/// A child that started and then exited non-zero counts as started.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct Starts {
    pub attempts: u64,
    pub started: u64,
    pub failed: u64,
}

/// Mail-wait wakes, and how the latest wait was woken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Wakes {
    /// Wakes by a commit's ring.
    pub rings: u64,
    /// Wakes by the safety poll (only on a machine that sets
    /// `MDKG_WAKE_SAFETY_MS`), or by the poll interval while polling.
    pub safety_polls: u64,
    /// `socket` (the doorbell) or `polling`, as of the latest wait; null
    /// before the first.
    pub mode: Option<WakeMode>,
    /// Why the latest wait polls; null when it doesn't.
    pub mode_reason: Option<String>,
    /// Every timer that wakes this process when nothing happens, by name:
    /// its interval, its wakes so far and why it exists. The mail wait's
    /// are `mail_safety_poll` (its wakes as `safety_polls`), its deadline
    /// (`mail_wait_deadline`) and, while it polls, `mail_stop_look`.
    /// Absent from a record an older build wrote.
    #[serde(default)]
    pub timers: Vec<Timer>,
}

/// One timer of a supervisor's: the only periodic wakes an idle
/// supervisor has, each named with its reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Timer {
    pub name: String,
    /// Its interval now, in ms.
    pub every_ms: u64,
    /// Its wakes since this process began.
    pub wakes: u64,
    pub reason: String,
}

/// The doorbell mailbox a supervisor's counts writer waits on: no agent's,
/// so only [`ask_counts`] and an untargeted commit ring it.
pub fn counts_mailbox(supervisor_id: &str) -> String {
    format!("supervisor-counts:{supervisor_id}")
}

/// Asks supervisor `supervisor_id`, of the store at `store`, to write its
/// record's counts now: one ring of its counts writer's doorbell. Its
/// `at_ms` then moves on; an older build has no such writer and nothing
/// happens. How many sockets it rang.
pub fn ask_counts(store: &Path, supervisor_id: &str) -> usize {
    mdkg_api::wake::ring_mailboxes(store, [counts_mailbox(supervisor_id)])
}

/// A supervisor's timer, counted in its [`Counts`] as a [`Timer`]. Call
/// [`TimedWake::every`] when the timer starts or its interval changes, and
/// [`TimedWake::woke`] each time it wakes the process.
#[derive(Debug)]
pub struct TimedWake {
    name: &'static str,
    reason: &'static str,
}

/// Each timer's interval (ms) and wakes, with its reason, by name.
type Timers = BTreeMap<&'static str, (&'static str, u64, u64)>;
static TIMERS: Mutex<Timers> = Mutex::new(BTreeMap::new());

impl TimedWake {
    pub const fn new(name: &'static str, reason: &'static str) -> Self {
        Self { name, reason }
    }

    /// Records the timer's interval now, listing it from here on.
    pub fn every(&self, every: std::time::Duration) {
        let ms = u64::try_from(every.as_millis()).unwrap_or(u64::MAX);
        let mut timers = TIMERS.lock().unwrap_or_else(|e| e.into_inner());
        timers.entry(self.name).or_insert((self.reason, 0, 0)).1 = ms;
    }

    /// Counts one wake.
    pub fn woke(&self) {
        let mut timers = TIMERS.lock().unwrap_or_else(|e| e.into_inner());
        timers.entry(self.name).or_insert((self.reason, 0, 0)).2 += 1;
    }
}

/// The mail wait's own timers, as [`Timer`]s. Its safety poll's wakes are
/// the wake channel's `safety_polls`; its interval is the latest wait's
/// longest block, which is the poll gap while it polls.
const MAIL_SAFETY_POLL: &str = "mail_safety_poll";
const MAIL_SAFETY_REASON: &str = "an idle mail wait looks again in case a writer didn't ring the \
     doorbell, only when the machine sets MDKG_WAKE_SAFETY_MS; while it polls, this is its every \
     look, backing off while it finds nothing";
const MAIL_STOP_LOOK: &str = "mail_stop_look";
const MAIL_STOP_REASON: &str =
    "a mail wait with no doorbell to ring asks whether it should stop, between its looks";
const MAIL_DEADLINE: &str = "mail_wait_deadline";
const MAIL_DEADLINE_REASON: &str = "the mail wait ends at its deadline and the supervisor waits again: \
     agents up --wait (at least 30 s under a supervisor), else a week, sooner for a retry or \
     cooldown it set";

fn timers(wake: &mdkg_api::wake::Health) -> Vec<Timer> {
    // Listed while the latest wait has one (a safety poll the machine set,
    // or a polling waiter's gap), or once it has woken.
    let safety = wake
        .period_ms
        .or_else(|| (wake.safety_polls > 0).then_some(0));
    let mail = [
        safety.map(|every_ms| Timer {
            name: MAIL_SAFETY_POLL.into(),
            every_ms,
            wakes: wake.safety_polls,
            reason: MAIL_SAFETY_REASON.into(),
        }),
        (wake.polls == Some(true) || wake.stop_looks > 0).then(|| Timer {
            name: MAIL_STOP_LOOK.into(),
            every_ms: mdkg_api::wake::STOP_LOOK_MS,
            wakes: wake.stop_looks,
            reason: MAIL_STOP_REASON.into(),
        }),
        wake.span_ms.map(|span| Timer {
            name: MAIL_DEADLINE.into(),
            every_ms: span,
            wakes: wake.deadlines,
            reason: MAIL_DEADLINE_REASON.into(),
        }),
    ];
    let timers = TIMERS.lock().unwrap_or_else(|e| e.into_inner());
    mail.into_iter()
        .flatten()
        .chain(
            timers
                .iter()
                .map(|(name, (reason, every_ms, wakes))| Timer {
                    name: (*name).into(),
                    every_ms: *every_ms,
                    wakes: *wakes,
                    reason: (*reason).into(),
                }),
        )
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WakeMode {
    Socket,
    Polling,
}

impl Counts {
    /// This process's counts now.
    pub fn now(since_ms: u64) -> Self {
        use mdkg_git::children::{Kind, starts};
        let s = |kind| {
            let n = starts(kind);
            Starts {
                attempts: n.attempts,
                started: n.started,
                failed: n.failed,
            }
        };
        let wake = mdkg_api::wake::health();
        Counts {
            schema: COUNTS_SCHEMA.into(),
            since_ms,
            at_ms: mdkg_format::time::now_ms(),
            spawns: Spawns {
                harness: s(Kind::Harness),
                mdkg_cli: s(Kind::Cli),
                git: s(Kind::Git),
            },
            wakes: Wakes {
                rings: wake.rings,
                safety_polls: wake.safety_polls,
                mode: wake.polls.map(|p| {
                    if p {
                        WakeMode::Polling
                    } else {
                        WakeMode::Socket
                    }
                }),
                timers: timers(&wake),
                mode_reason: wake.reason,
            },
        }
    }
}

/// What the supervisor hands its re-exec ([`ENV`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Inherited {
    pid: u32,
    supervisor_id: String,
    #[serde(default)]
    stopped: Vec<String>,
}

/// The id and stopped agents this process was re-execed with, if any. One
/// for another pid, or one that doesn't parse, is ignored.
pub fn inherited() -> Option<(String, Vec<String>)> {
    let value = std::env::var_os(ENV)?;
    parse_inherited(value.to_str()?, std::process::id())
}

fn parse_inherited(value: &str, pid: u32) -> Option<(String, Vec<String>)> {
    let inherited: Inherited = serde_json::from_str(value).ok()?;
    (inherited.pid == pid && uuid::Uuid::parse_str(&inherited.supervisor_id).is_ok())
        .then_some((inherited.supervisor_id, inherited.stopped))
}

/// The value of [`ENV`] for this process's re-exec.
pub fn handoff(supervisor_id: &str, stopped: &[String]) -> String {
    serde_json::to_string(&Inherited {
        pid: std::process::id(),
        supervisor_id: supervisor_id.into(),
        stopped: stopped.to_vec(),
    })
    .unwrap_or_default()
}

/// One coordinator holder per supervisor and watch. The supervisor ID
/// survives exec but changes on a fresh start, even if the watch resumes.
/// A delayed `release` from the old supervisor can only match its own lease.
pub(crate) fn turn_holder(launcher: &str, supervisor_id: &str, watch_id: &str) -> String {
    use sha2::{Digest, Sha256};

    let key = format!("mdkg.run.turn-holder.v1\n{supervisor_id}\n{watch_id}");
    let digest = Sha256::digest(key.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    let id = uuid::Builder::from_custom_bytes(bytes).into_uuid();
    format!("{launcher}@run-{}", id.simple())
}

/// What a supervisor's room-lease holder name carries before its id.
const LEASE_HOLDER: &str = "mdkg-supervisor-";

/// The holder a supervisor with `supervisor_id` takes the room-supervisor
/// lease as (`mdkg_api::leases::supervisor`): `mdkg-supervisor-<id>`, the
/// id's 32 hex digits, 48 bytes whatever the launcher is called. A re-exec
/// keeps the id, so it renews the lease it holds rather than claiming it
/// again. `None` for an id that isn't a supervisor's (a UUID).
pub fn lease_holder(supervisor_id: &str) -> Option<String> {
    let id = uuid::Uuid::parse_str(supervisor_id).ok()?;
    Some(format!("{LEASE_HOLDER}{}", id.simple()))
}

/// Whether the room-supervisor lease `holder` has is a supervisor's of
/// `run_dir` that's provably gone, so it may be released as that holder.
/// It takes evidence, never a name: a record whose id is the holder's and
/// that names this holder ([`Record::room_holder`]), whose lock nothing
/// holds, and whose process is provably absent ([`process_absent`]). No
/// record, a record that doesn't name the holder, a held lock or a process
/// that can't be told apart from a live one is never gone: the lease then
/// waits for its TTL.
pub fn holder_gone(run_dir: &Path, holder: &str) -> bool {
    let Some(id) = holder
        .strip_prefix(LEASE_HOLDER)
        .and_then(|hex| uuid::Uuid::try_parse(hex).ok())
        .map(|id| id.hyphenated().to_string())
    else {
        return false;
    };
    let Ok(Some(dir)) = super::files::folder(run_dir, "supervisors", false) else {
        return false;
    };
    if live_lock(&dir.join(format!("{id}.lock"))) != Some(false) {
        return false;
    }
    read_record(&dir.join(format!("{id}.json"))).is_ok_and(|record| {
        record.supervisor_id == id
            && record.room_holder.as_deref() == Some(holder)
            && process_absent(&record)
    })
}

/// Whether `record`'s process is provably gone: no process runs with its
/// pid, or one runs that started at another time than the record holds
/// (the pid was reused). A record without a start time, or a process whose
/// start time can't be read, proves nothing unless `kill(pid, 0)` finds no
/// such process.
fn process_absent(record: &Record) -> bool {
    match ProcessStart::read(record.pid) {
        Ok(None) => true,
        Ok(Some(now)) => {
            now.compare(
                record.pid_started_at.as_deref(),
                record.pid_start_token.as_ref(),
            ) == Some(StartComparison::Other)
        }
        Err(_) => mdkg_session::host::pid_absent(record.pid),
    }
}

/// A registered supervisor. Dropping it removes its record and lock; an
/// exec, which runs no Drop, leaves both for the next image to take over.
#[derive(Debug)]
pub struct Registered {
    lock: File,
    dir: PathBuf,
    record: Mutex<Record>,
    /// When this image registered: its counts start here.
    since_ms: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        let id = self.id().to_string();
        super::events::warn(super::events::record(
            self.run_dir(),
            &id,
            super::events::Kind::Stopped,
            super::events::Note::default(),
        ));
        fs::remove_file(self.dir.join(format!("{id}.json"))).ok();
        fs::remove_file(self.dir.join(format!("{id}.lock"))).ok();
        let _ = self.lock.unlock();
    }
}

impl Registered {
    /// Registers this process for `agents`, under the id it inherited
    /// across a re-exec, else a new one. Records left by supervisors that
    /// are gone are removed first. A missing store directory returns
    /// `None` without creating it.
    pub fn register(
        run_dir: &Path,
        agents: &[String],
        build: Option<Build>,
        inherited: Option<&str>,
    ) -> Result<Option<Self>, RunError> {
        let Some(dir) = super::files::folder(run_dir, "supervisors", true)? else {
            return Ok(None);
        };
        let id = inherited
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let earlier = read_record(&dir.join(format!("{id}.json"))).ok();
        let vanished = prune(&dir, &id, ProcessStart::read);
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(super::files::flags())
            .open(dir.join(format!("{id}.lock")))
            .map_err(|e| RunError::io("can't open the supervisor record lock", e))?;
        #[expect(
            clippy::disallowed_methods,
            reason = "serializes publication of a supervisor record"
        )]
        lock.try_lock().map_err(|e| {
            RunError::failure(
                "io.write_failed",
                format!("can't lock the supervisor record: {e}"),
            )
        })?;
        let earlier = earlier.filter(|r| r.supervisor_id == id);
        let re_exec = earlier.is_some();
        let started_ms = earlier.map_or_else(mdkg_format::time::now_ms, |r| r.started_ms);
        let pid = std::process::id();
        let start = ProcessStart::read(pid).ok().flatten();
        let record = Record {
            schema: SCHEMA.into(),
            supervisor_id: id,
            pid,
            pid_started_at: start.as_ref().map(|s| s.text.clone()),
            pid_start_token: start.map(|s| s.token),
            started_ms,
            build,
            build_since_ms: Some(mdkg_format::time::now_ms()),
            agents: agents
                .iter()
                .map(|a| (a.clone(), AgentState::Idle))
                .collect(),
            env_tracked: true,
            counts: None,
            store_newer: None,
            sync_wait: None,
            incarnation: Some(super::events::incarnation().into()),
            room_holder: None,
        };
        let registered = Self {
            lock,
            dir,
            record: Mutex::new(record.clone()),
            since_ms: mdkg_format::time::now_ms(),
        };
        registered.refresh_counts()?;
        let run_dir = registered.run_dir();
        for gone in vanished {
            super::events::warn(super::events::record_vanished(
                run_dir,
                &gone.supervisor_id,
                gone.pid,
                gone.pid_started_at,
            ));
        }
        super::events::warn(super::events::record(
            run_dir,
            &record.supervisor_id,
            super::events::Kind::Started,
            super::events::Note {
                reason: re_exec.then_some("re_exec"),
                ..super::events::Note::default()
            },
        ));
        // Every agent starts idle.
        for agent in record.agents.keys() {
            registered.event(super::events::Kind::Idle, agent, None, None);
        }
        Ok(Some(registered))
    }

    pub fn id(&self) -> String {
        self.record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .supervisor_id
            .clone()
    }

    /// Records that this supervisor holds the room-supervisor lease as
    /// `holder`, so a later start can prove that lease gone with it
    /// ([`holder_gone`]). Until it's written, nobody can.
    pub fn hold_room(&self, holder: &str) -> Result<(), RunError> {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        record.room_holder = Some(holder.to_string());
        self.write(&mut record)
    }

    pub fn run_dir(&self) -> &Path {
        // `<run dir>/supervisors`
        self.dir.parent().unwrap_or(&self.dir)
    }

    /// The agents drained so far.
    pub fn stopped(&self) -> Vec<String> {
        self.record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .agents
            .iter()
            .filter(|(_, s)| **s == AgentState::Stopped)
            .map(|(a, _)| a.clone())
            .collect()
    }

    /// Records `agent`'s state. A stopped agent stays stopped.
    pub fn set(&self, agent: &str, state: AgentState) -> Result<(), RunError> {
        self.set_at(agent, state, None)
    }

    /// [`Registered::set`], with the number of the turn a `running` state
    /// starts, for its lifecycle event.
    pub fn set_at(
        &self,
        agent: &str,
        state: AgentState,
        turn: Option<u64>,
    ) -> Result<(), RunError> {
        self.set_for(agent, state, turn, None, None)
    }

    /// [`Registered::set_at`], with the reason a `running` state's
    /// lifecycle event gives (a diagnostic code): `resumed_after_restart`
    /// for a turn a restarted supervisor runs with no new mail, and
    /// `claimed_task` for one that starts a task the last turn claimed.
    /// A `running` state's event names `turn_id`, the turn's id, too.
    pub fn set_for(
        &self,
        agent: &str,
        state: AgentState,
        turn: Option<u64>,
        reason: Option<&str>,
        turn_id: Option<&str>,
    ) -> Result<(), RunError> {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        match record.agents.get(agent) {
            Some(AgentState::Stopped) => return Ok(()),
            Some(s) if *s == state => return Ok(()),
            _ => (),
        }
        record.agents.insert(agent.into(), state);
        self.write(&mut record)?;
        // `event` reads the id under the same lock.
        drop(record);
        let kind = match state {
            AgentState::Idle => super::events::Kind::Idle,
            AgentState::Running => super::events::Kind::TurnStarted,
            AgentState::Stopped => super::events::Kind::Stopped,
        };
        let running = state == AgentState::Running;
        self.event_note(
            kind,
            agent,
            super::events::Note {
                turn: turn.filter(|_| running),
                turn_id: turn_id.filter(|_| running),
                reason: reason.filter(|_| running),
                ..super::events::Note::default()
            },
        );
        Ok(())
    }

    /// Writes the record with this process's counts now. `agents up` calls
    /// it when a reader asks ([`ask_counts`]) and at each untargeted commit
    /// to the store, never on a timer; turns and state changes write the
    /// record too.
    pub fn refresh_counts(&self) -> Result<(), RunError> {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        self.write(&mut record)
    }

    /// Records a lifecycle event about `agent`; best effort.
    pub fn event(
        &self,
        kind: super::events::Kind,
        agent: &str,
        turn: Option<u64>,
        reason: Option<&str>,
    ) {
        self.event_note(
            kind,
            agent,
            super::events::Note {
                turn,
                reason,
                ..super::events::Note::default()
            },
        );
    }

    /// Records `kind` about `agent` with `note`'s turn, reason and cause.
    pub fn event_note(
        &self,
        kind: super::events::Kind,
        agent: &str,
        note: super::events::Note<'_>,
    ) {
        super::events::warn(super::events::record(
            self.run_dir(),
            &self.id(),
            kind,
            super::events::Note {
                agent: Some(agent),
                ..note
            },
        ));
    }

    /// Records, once, that this supervisor found the store at a newer
    /// build's versions (`what`); a later call keeps the first. A failed
    /// write records nothing, so the next call writes again.
    pub fn note_store_newer(&self, what: &str) -> Result<(), RunError> {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        if record.store_newer.is_some() {
            return Ok(());
        }
        record.store_newer = Some(what.into());
        let written = self.write(&mut record);
        if written.is_err() {
            record.store_newer = None;
        }
        written
    }

    /// Records that this supervisor's start waited `waited_s` seconds for
    /// a graph writer mid-commit before it went on.
    pub fn note_sync_waited(&self, waited_s: u64) -> Result<(), RunError> {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        record.sync_wait = Some(SyncWait {
            waited_s,
            outcome: SyncOutcome::Waited,
            code: None,
        });
        self.write(&mut record)
    }

    fn write(&self, record: &mut Record) -> Result<(), RunError> {
        record.counts = Some(Counts::now(self.since_ms));
        let bytes = serde_json::to_vec(record)
            .map_err(|e| RunError::failure("io.write_failed", e.to_string()))?;
        super::files::replace(
            &self.dir.join(format!("{}.json", record.supervisor_id)),
            &bytes,
        )
        .map_err(|e| RunError::io("can't write the supervisor record", e))
    }
}

/// Records on supervisor `supervisor_id`'s record that its re-exec, this
/// process, ended after waiting `waited_s` seconds for a graph writer
/// that was still mid-commit (`code`), so `agents status` shows why it's
/// gone. Only the record this process wrote before its exec (same id, same
/// pid) is changed, under its lock, which the exec let go; anything else
/// is left alone. Best effort: the caller warns on an error.
pub fn note_sync_failed(
    run_dir: &Path,
    supervisor_id: &str,
    waited_s: u64,
    code: &str,
) -> Result<(), RunError> {
    let Some(dir) = super::files::folder(run_dir, "supervisors", false)? else {
        return Ok(());
    };
    let path = dir.join(format!("{supervisor_id}.json"));
    let Ok(mut record) = read_record(&path) else {
        return Ok(());
    };
    if record.supervisor_id != supervisor_id || record.pid != std::process::id() {
        return Ok(());
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(super::files::flags())
        .open(dir.join(format!("{supervisor_id}.lock")))
        .map_err(|e| RunError::io("can't open the supervisor record lock", e))?;
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes removal of a supervisor record"
    )]
    lock.try_lock().map_err(|e| {
        RunError::failure(
            "io.write_failed",
            format!("can't lock the supervisor record: {e}"),
        )
    })?;
    record.sync_wait = Some(SyncWait {
        waited_s,
        outcome: SyncOutcome::Failed,
        code: Some(code.into()),
    });
    let bytes = serde_json::to_vec(&record)
        .map_err(|e| RunError::failure("io.write_failed", e.to_string()))?;
    super::files::replace(&path, &bytes)
        .map_err(|e| RunError::io("can't write the supervisor record", e))
}

/// Why a supervisor ended, kept per agent once its process is gone, so a
/// client that doesn't hold its output can still tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    /// It ran its `--max-turns`.
    Cap,
    /// Its trigger is `manual`: a watch runs it no turns.
    Manual,
    /// Its receiver mode changed (interactive to headless or back): start
    /// it again to run it in its new mode.
    ModeChanged,
    /// `--once`: what was waiting ran.
    Once,
    /// Drained by `agents stop`.
    Drained,
    /// Stopped by SIGTERM, its turns finished.
    Signal,
    /// It failed; `code` says why.
    Failed,
}

const EXIT_SCHEMA: &str = "mdkg.run.supervisor_exit.v1";
const EXITS: &str = "supervisor-exits";

/// How an agent's last supervisor ended: `<run dir>/supervisor-exits/
/// <agent>.json`, written by the holder of the agent's progress lock as
/// it lets go, naming that lock's watch. It counts only while the agent's
/// progress names the same watch, finished ([`current_exit`]): a later
/// run starts or resumes a watch and so hides it, with nothing to clear.
/// A supervisor killed outright (SIGKILL, a crash) writes none, so the
/// one there is older or absent: unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Exit {
    pub schema: String,
    pub supervisor_id: String,
    pub reason: ExitReason,
    /// The failure's diagnostic code, with `failed` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// When it exited, in ms since the epoch.
    pub at_ms: u64,
    /// The watch it ended: its progress record's `watch_id`. A record
    /// without one (from before #20977) never counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_id: Option<String>,
}

/// `agent`'s exit record in `dir`. A name that isn't an agent's (a path,
/// `..`, an absolute name from a forged handoff) is refused, so a record
/// is only ever written inside `dir` (#20977).
fn exit_path(dir: &Path, agent: &str) -> Result<PathBuf, RunError> {
    mdkg_session::state::check_name(agent)?;
    Ok(dir.join(format!("{}.json", mdkg_session::state::file_name(agent))))
}

/// Records why supervisor `supervisor_id` is letting go of the agent
/// whose progress lock is `held`, naming that lock's watch (#20977).
/// Only a holder writes: a released lock writes nothing, so a run that
/// let the agent go never overwrites a later one's reason. Best effort:
/// a failure is the caller's warning, never its exit code.
pub fn record_exit(
    run_dir: &Path,
    supervisor_id: &str,
    held: &super::progress::Locked,
    reason: ExitReason,
    code: Option<&str>,
) -> Result<(), RunError> {
    if held.released() {
        return Ok(());
    }
    let Some(record) = held.record() else {
        return Ok(());
    };
    let Some(dir) = super::files::folder(run_dir, EXITS, true)? else {
        return Ok(());
    };
    let path = exit_path(&dir, &record.agent)?;
    let exit = Exit {
        schema: EXIT_SCHEMA.into(),
        supervisor_id: supervisor_id.into(),
        reason,
        code: code.map(str::to_string),
        at_ms: mdkg_format::time::now_ms(),
        watch_id: Some(record.watch_id.clone()),
    };
    let bytes = serde_json::to_vec(&exit)
        .map_err(|e| RunError::failure("io.write_failed", e.to_string()))?;
    super::files::replace(&path, &bytes)
        .map_err(|e| RunError::io("can't record why the supervisor exited", e))?;
    let why = serde_json::to_value(reason)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    let why = match code {
        Some(code) => format!("{why}:{code}"),
        None => why,
    };
    super::events::warn(super::events::record(
        run_dir,
        supervisor_id,
        super::events::Kind::Exited,
        super::events::Note {
            agent: Some(&record.agent),
            reason: Some(&why),
            ..super::events::Note::default()
        },
    ));
    Ok(())
}

/// Whether a live supervisor runs `agent` and hasn't drained it: then its
/// last exit isn't shown, whatever older supervisor still names it.
pub fn holds(found: &[Found], agent: &str) -> bool {
    found.iter().any(|f| {
        f.live
            && f.record
                .agents
                .get(agent)
                .is_some_and(|s| *s != AgentState::Stopped)
    })
}

/// `agent`'s exit record as it is, if one is readable. Unreadable or
/// foreign records read as none: the reason is then unknown.
/// [`current_exit`] decides whether it still counts.
pub fn last_exit(run_dir: &Path, agent: &str) -> Option<Exit> {
    let dir = super::files::folder(run_dir, EXITS, false).ok()??;
    let bytes = read_owned(&exit_path(&dir, agent).ok()?, "a supervisor exit record").ok()?;
    serde_json::from_slice::<Exit>(&bytes)
        .ok()
        .filter(|e| e.schema == EXIT_SCHEMA)
}

/// How `agent`'s last run ended, when that's still the news: its exit
/// record names the watch `progress` (the agent's current progress
/// record) names, and that watch is finished. A later run that started
/// or resumed a watch, a record from before watches were named, or none
/// at all: `None`, never a guess.
pub fn current_exit(
    run_dir: &Path,
    agent: &str,
    progress: Option<&mdkg_session::progress::Record>,
) -> Option<Exit> {
    let progress = progress.filter(|p| p.finished && p.agent == agent)?;
    last_exit(run_dir, agent).filter(|e| e.watch_id.as_deref() == Some(progress.watch_id.as_str()))
}

/// Removes the records and locks of supervisors that are gone, except
/// `keep`'s, which this process is about to take over, and returns the
/// records it removed: supervisors that ended without dropping theirs
/// (killed, or crashed).
fn prune(
    dir: &Path,
    keep: &str,
    started: impl Fn(u32) -> std::io::Result<Option<ProcessStart>>,
) -> Vec<Record> {
    let mut gone = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return gone;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        if id == keep || uuid::Uuid::parse_str(id).is_err() {
            continue;
        }
        if live_lock(&dir.join(format!("{id}.lock"))) == Some(false) {
            let record = read_record(&path).ok();
            if record
                .as_ref()
                .is_none_or(|r| re_execing(r, &started) == Some(false))
            {
                fs::remove_file(&path).ok();
                fs::remove_file(dir.join(format!("{id}.lock"))).ok();
                gone.extend(record.filter(|r| r.supervisor_id == id));
            }
        }
    }
    gone
}

/// Whether a record whose lock is free belongs to a supervisor in the
/// middle of a re-exec: its process alive, with the start time it
/// recorded. Linux clock shifts can make the starts near. An unreadable
/// identity leaves this unknown and prevents pruning.
fn re_execing(
    record: &Record,
    started: impl FnOnce(u32) -> std::io::Result<Option<ProcessStart>>,
) -> Option<bool> {
    if record.pid_started_at.is_none() && record.pid_start_token.is_none() {
        return Some(false);
    }
    match started(record.pid) {
        Ok(Some(now)) => now
            .compare(
                record.pid_started_at.as_deref(),
                record.pid_start_token.as_ref(),
            )
            .map(|s| s != StartComparison::Other),
        Ok(None) => Some(false),
        Err(_) => None,
    }
}

/// Whether the lock is held: `None` when it can't be told.
fn live_lock(path: &Path) -> Option<bool> {
    let lock = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(super::files::flags())
        .open(path)
    {
        Ok(lock) => lock,
        // A record without its lock: its supervisor dropped it, or never took it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    let acquired = lock.try_lock_shared();
    match acquired {
        Ok(()) => Some(false),
        Err(fs::TryLockError::WouldBlock) => Some(true),
        Err(fs::TryLockError::Error(_)) => None,
    }
}

/// An owned, protected regular file of at most [`CAP`], read whole.
fn read_owned(path: &Path, what: &str) -> Result<Vec<u8>, RunError> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(super::files::flags())
        .open(path)
        .map_err(|e| RunError::io(&format!("can't open {what}"), e))?;
    let m = file
        .metadata()
        .map_err(|e| RunError::io(&format!("can't inspect {what}"), e))?;
    if !m.is_file()
        || m.len() > CAP
        || m.uid() != rustix::process::geteuid().as_raw()
        || m.mode() & 0o022 != 0
    {
        return Err(RunError::failure(
            "io.read_failed",
            format!("{what} isn't an owned, protected regular file of at most 1 MiB"),
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(CAP + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| RunError::io(&format!("can't read {what}"), e))?;
    Ok(bytes)
}

fn read_record(path: &Path) -> Result<Record, RunError> {
    let bytes = read_owned(path, "a supervisor record")?;
    let record: Record = serde_json::from_slice(&bytes)
        .map_err(|_| RunError::failure("io.read_failed", "invalid supervisor record"))?;
    if record.schema != SCHEMA {
        return Err(RunError::failure(
            "io.read_failed",
            "unknown supervisor record schema",
        ));
    }
    Ok(record)
}

/// A supervisor record as a reader finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub record: Record,
    /// Its supervisor still holds the record's lock, or is re-execing.
    pub live: bool,
}

/// Every supervisor record, oldest first, live or stale. Read-only: stale
/// records are left for the next supervisor to remove. Unreadable records
/// are returned as problems.
pub fn list(run_dir: &Path) -> Result<(Vec<Found>, Vec<String>), RunError> {
    list_with(run_dir, ProcessStart::read)
}

pub(crate) fn list_with(
    run_dir: &Path,
    started: impl Fn(u32) -> std::io::Result<Option<ProcessStart>>,
) -> Result<(Vec<Found>, Vec<String>), RunError> {
    let Some(dir) = super::files::folder(run_dir, "supervisors", false)? else {
        return Ok((Vec::new(), Vec::new()));
    };
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(e) => return Err(RunError::io("can't list supervisor records", e)),
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                .map(str::to_string)
        })
        .collect();
    // UUIDv7s sort by their start time.
    ids.sort();
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for id in ids {
        // The lock first: a supervisor that ends between the two reads
        // removes its record, and a record read after its lock reads as live
        // only if it was live at the lock check.
        let live = live_lock(&dir.join(format!("{id}.lock")));
        match read_record(&dir.join(format!("{id}.json"))) {
            Ok(record) if record.supervisor_id == id => found.push(Found {
                live: live == Some(true)
                    || (live == Some(false) && re_execing(&record, &started) == Some(true)),
                record,
            }),
            Ok(_) => problems.push(format!("supervisor record {id} names another id")),
            Err(e) if e.code == "io.not_found" => (),
            Err(e) => problems.push(format!("supervisor record {id}: {}", e.message)),
        }
    }
    Ok((found, problems))
}

/// The agents run by a live supervisor whose turns may inherit the
/// launcher's whole environment whatever the config says, because nothing
/// confirms it is a 0.7.2 or later build. Two pieces of evidence:
/// - a live supervisor record without `env_tracked` (0.7.1);
/// - a live launcher's process build receipt (`agents up` writes one
///   from 0.7.0 on) with no live `env_tracked` record of the same pid:
///   0.7.0, which keeps no record, or any build whose registration
///   failed.
///
/// Sorted, each name once. Names only.
pub fn unconfirmed_env(found: &[Found], processes: &[crate::builds::Process]) -> Vec<String> {
    let tracked = |pid: u32| {
        found
            .iter()
            .any(|f| f.live && f.record.env_tracked && f.record.pid == pid)
    };
    let mut names: Vec<String> = found
        .iter()
        .filter(|f| f.live && !f.record.env_tracked)
        .flat_map(|f| f.record.agents.keys().cloned())
        .chain(
            processes
                .iter()
                .filter(|p| p.kind == crate::builds::Kind::Launcher && !tracked(p.pid))
                .flat_map(|p| p.agents.iter().cloned()),
        )
        .collect();
    names.sort();
    names.dedup();
    names
}

/// One line per live supervisor that found the coordinator store at a
/// newer build's versions than it reads ([`Record::store_newer`]): its
/// id, pid, build and agents, and what it found.
pub fn store_newer(found: &[Found]) -> Vec<String> {
    found
        .iter()
        .filter(|f| f.live)
        .filter_map(|f| {
            let what = f.record.store_newer.as_deref()?;
            let build = f.record.build.as_ref().map_or_else(String::new, |b| {
                format!(", mdkg {} at {}", b.version, b.commit)
            });
            let agents = f
                .record
                .agents
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!(
                "supervisor {} (pid {}{build}; agents {agents}): {what}",
                f.record.supervisor_id, f.record.pid
            ))
        })
        .collect()
}

/// The live supervisor running `agent`, with its state there.
pub fn running(found: &[Found], agent: &str) -> Option<(Record, AgentState)> {
    found.iter().rev().filter(|f| f.live).find_map(|f| {
        f.record
            .agents
            .get(agent)
            .map(|state| (f.record.clone(), *state))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_dir() -> (super::super::files::Scratch, PathBuf) {
        let scratch = super::super::files::Scratch::new("supervisor-registry");
        let run = scratch.run_dir();
        (scratch, run)
    }

    /// An exit record names its progress lock's watch and counts only
    /// while the agent's progress names that watch, finished: a later
    /// run's start or resume hides it with nothing to clear, a released
    /// lock writes nothing, a name that isn't an agent's is refused, and a
    /// record from before watches were named, or one that isn't the user's
    /// protected file, reads as none (#20587, #20921, #20977).
    #[test]
    fn an_exit_counts_only_for_the_finished_watch_it_names() {
        use super::super::progress::Locked;
        let (_scratch, run) = run_dir();
        let graph = uuid::Uuid::now_v7();
        let inspect = |agent: &str| mdkg_session::progress::inspect(&run, graph, agent).unwrap();
        let shown = |agent: &str| current_exit(&run, agent, inspect(agent).as_ref());

        // A run ends with a cap: shown once its watch is finished.
        let mut alice = Locked::open(&run, graph, "alice").unwrap();
        alice.start(&"a".repeat(64), None).unwrap();
        let first = alice.record().unwrap().watch_id.clone();
        record_exit(&run, "sup-1", &alice, ExitReason::Cap, None).unwrap();
        assert!(shown("alice").is_none(), "not while its watch runs");
        alice.finish().unwrap();
        let exit = shown("alice").expect("cap shown");
        assert_eq!(exit.reason, ExitReason::Cap);
        assert_eq!(exit.watch_id.as_deref(), Some(first.as_str()));
        assert_eq!(exit.supervisor_id, "sup-1");
        drop(alice);

        // A later run starts a new watch: the old reason is hidden, though
        // nothing cleared its file; then that run's own reason shows.
        let mut alice = Locked::open(&run, graph, "alice").unwrap();
        alice.start(&"a".repeat(64), None).unwrap();
        assert_ne!(alice.record().unwrap().watch_id, first);
        assert!(
            shown("alice").is_none(),
            "an older watch's reason is hidden"
        );
        assert!(
            last_exit(&run, "alice").is_some(),
            "its file is still there"
        );
        // Released (drained), then a write by that run is a no-op.
        record_exit(&run, "sup-2", &alice, ExitReason::Drained, None).unwrap();
        alice.release().unwrap();
        record_exit(&run, "sup-2", &alice, ExitReason::Failed, Some("x.y")).unwrap();
        let exit = shown("alice").expect("drained shown");
        assert_eq!(
            (exit.reason, exit.supervisor_id.as_str()),
            (ExitReason::Drained, "sup-2")
        );
        drop(alice);

        // A failure carries its code; a manual trigger is its own reason.
        let mut bob = Locked::open(&run, graph, "b:ob").unwrap();
        bob.start(&"b".repeat(64), None).unwrap();
        record_exit(
            &run,
            "sup-3",
            &bob,
            ExitReason::Failed,
            Some("coord.store_failed"),
        )
        .unwrap();
        bob.finish().unwrap();
        let exit = shown("b:ob").unwrap();
        assert_eq!(exit.reason, ExitReason::Failed);
        assert_eq!(exit.code.as_deref(), Some("coord.store_failed"));
        drop(bob);

        // A record whose watch isn't named (an older build's) never counts.
        let path = run.join(EXITS).join("alice.json");
        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("watch_id");
        super::super::files::replace(&path, &serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(last_exit(&run, "alice").is_some());
        assert!(shown("alice").is_none());

        // A name that isn't an agent's makes no path: nothing outside.
        let outside = run.join("outside");
        for bad in [
            outside.to_str().unwrap().to_string(),
            "../outside".to_string(),
            "a/../../outside".to_string(),
            ".hidden".to_string(),
        ] {
            let dir = super::super::files::folder(&run, EXITS, false)
                .unwrap()
                .unwrap();
            assert!(exit_path(&dir, &bad).is_err(), "{bad}");
            assert!(last_exit(&run, &bad).is_none());
        }
        assert!(!outside.with_extension("json").exists());

        // A group-writable record isn't trusted.
        let path = run
            .join(EXITS)
            .join(format!("{}.json", mdkg_session::state::file_name("b:ob")));
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o666)).unwrap();
        assert!(last_exit(&run, "b:ob").is_none());
    }

    #[test]
    fn an_older_builds_live_supervisor_names_its_agents_as_untracked() {
        let (_scratch, run) = run_dir();
        let agents = vec!["alice".to_string(), "bob".to_string()];
        // A launcher's receipt with no supervisor record: 0.7.0, which
        // keeps none, or a build whose registration failed.
        let exe = std::env::current_exe().unwrap();
        let build = Build {
            version: "0.7.0".into(),
            commit: "0".repeat(40),
            dirty: Some(false),
            built: "2026-10-28T00:00:00Z".into(),
        };
        let _receipt = crate::builds::publish(
            &run,
            crate::builds::Kind::Launcher,
            &exe,
            build.clone(),
            agents.clone(),
        )
        .unwrap()
        .unwrap();
        // An MCP server's receipt runs no agents' turns.
        let _mcp = crate::builds::publish(
            &run,
            crate::builds::Kind::Mcp,
            &exe,
            build,
            vec!["carol".into()],
        )
        .unwrap()
        .unwrap();
        let processes = crate::builds::live(&run).unwrap().processes;
        assert_eq!(processes.len(), 2);
        let (found, _) = list(&run).unwrap();
        assert_eq!(unconfirmed_env(&found, &processes), ["alice", "bob"]);
        // Its tracked record, same pid: confirmed.
        let reg = Registered::register(&run, &agents, None, None)
            .unwrap()
            .unwrap();
        let (found, _) = list(&run).unwrap();
        assert!(found[0].record.env_tracked);
        assert!(unconfirmed_env(&found, &processes).is_empty());
        assert!(unconfirmed_env(&found, &[]).is_empty());
        // A 0.7.1 record has no env_tracked: it still reads, and its
        // agents are named, with or without a receipt.
        let path = run.join("supervisors").join(format!("{}.json", reg.id()));
        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("env_tracked");
        fs::write(&path, old.to_string()).unwrap();
        let (found, problems) = list(&run).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(unconfirmed_env(&found, &[]), ["alice", "bob"]);
        assert_eq!(unconfirmed_env(&found, &processes), ["alice", "bob"]);
    }

    /// A room-lease holder is gone only on evidence (P3LEASE review 1 F5,
    /// F6): a record of its id that names it, its lock free, and its
    /// process provably absent. A live supervisor, a holder with no record
    /// or with a record that doesn't name it, a record whose process runs
    /// with no recorded start time, and any other name are never gone. A
    /// pid that runs with another start time (reused) is.
    #[test]
    fn a_room_lease_holder_is_gone_only_on_evidence() {
        let (_scratch, run) = run_dir();
        let dir = run.join("supervisors");
        let reg = Registered::register(&run, &["alice".to_string()], None, None)
            .unwrap()
            .unwrap();
        let id = reg.id();
        let holder = lease_holder(&id).expect("a supervisor id");
        assert_eq!(holder.len(), 48, "{holder}");
        assert!(holder.starts_with("mdkg-supervisor-"), "{holder}");
        assert!(!holder_gone(&run, &holder), "not recorded yet");
        reg.hold_room(&holder).unwrap();
        assert!(!holder_gone(&run, &holder), "a live supervisor's");
        let json = dir.join(format!("{id}.json"));
        let mut record: Record = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
        drop(reg);
        assert!(
            !holder_gone(&run, &holder),
            "no record left: wait for the TTL"
        );
        let leave = |r: &Record| {
            fs::write(&json, serde_json::to_vec(r).unwrap()).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&json, fs::Permissions::from_mode(0o600)).unwrap();
        };
        // This process runs, with its recorded start time: alive.
        leave(&record);
        assert!(!holder_gone(&run, &holder), "its process runs");
        // PID and displayed time match, but the kernel start differs.
        let mut reused = record.clone();
        reused.pid_start_token.as_mut().unwrap().native += 1;
        leave(&reused);
        assert!(holder_gone(&run, &holder), "a different native start");
        // No start time recorded, and the pid runs: alive (F6).
        let started = record.pid_started_at.take();
        let token = record.pid_start_token.take();
        leave(&record);
        assert!(!holder_gone(&run, &holder), "no start time, pid running");
        // The pid runs with another start time: reused, so gone.
        record.pid_started_at = Some("Thu Jan  1 00:00:00 1970".into());
        leave(&record);
        assert!(holder_gone(&run, &holder), "a reused pid");
        // A pid no process has: gone.
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        record.pid = dead;
        record.pid_started_at = started;
        record.pid_start_token = token;
        leave(&record);
        assert!(holder_gone(&run, &holder), "an absent pid");
        // A record that doesn't name this holder is no evidence (F5).
        record.room_holder = None;
        leave(&record);
        assert!(!holder_gone(&run, &holder), "the record names no holder");
        for other in ["root", "host", "mdkg-supervisor-", "peer@supervisor-x"] {
            assert!(!holder_gone(&run, other), "{other}");
        }
        assert!(lease_holder("not-a-uuid").is_none());
    }

    /// A failed write of the newer-store note records nothing, so the next
    /// call, once writes work again, writes it.
    #[test]
    fn a_newer_store_note_whose_write_failed_is_written_by_the_next_call() {
        use std::os::unix::fs::PermissionsExt;
        let (_scratch, run) = run_dir();
        let reg = Registered::register(&run, &["alice".to_string()], None, None)
            .unwrap()
            .unwrap();
        let folder = run.join("supervisors");
        let mode = |m| fs::set_permissions(&folder, fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let failed = reg.note_store_newer("store 6+msg5, this build reads 5+msg5");
        mode(0o700);
        assert!(failed.is_err(), "the write into a read-only folder failed");
        assert!(store_newer(&list(&run).unwrap().0).is_empty());
        reg.note_store_newer("store 6+msg5, this build reads 5+msg5")
            .unwrap();
        let lines = store_newer(&list(&run).unwrap().0);
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    /// A supervisor that found a newer build's store says so once, in its
    /// live record; a record without the field (an older build's) reads
    /// as none.
    #[test]
    fn a_newer_store_is_recorded_once_and_listed_while_live() {
        let (_scratch, run) = run_dir();
        let agents = vec!["alice".to_string(), "bob".to_string()];
        let reg = Registered::register(&run, &agents, None, None)
            .unwrap()
            .unwrap();
        let (found, _) = list(&run).unwrap();
        assert!(store_newer(&found).is_empty());
        reg.note_store_newer("store 6+msg5, this build reads 5+msg5")
            .unwrap();
        reg.note_store_newer("a later finding").unwrap();
        let (found, problems) = list(&run).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let lines = store_newer(&found);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains(&reg.id())
                && lines[0].contains("agents alice, bob")
                && lines[0].ends_with(": store 6+msg5, this build reads 5+msg5"),
            "{}",
            lines[0]
        );
        // An older build's record has no field: nothing to report.
        let path = run.join("supervisors").join(format!("{}.json", reg.id()));
        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("store_newer");
        fs::write(&path, old.to_string()).unwrap();
        let (found, problems) = list(&run).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(store_newer(&found).is_empty());
        // Gone: not listed.
        drop(reg);
        let (found, _) = list(&run).unwrap();
        assert!(store_newer(&found).is_empty());
    }

    #[test]
    fn a_record_of_many_long_named_agents_still_reads() {
        let (_scratch, run) = run_dir();
        // 600 agents with 120-character names: over 64 KiB of record.
        let agents: Vec<String> = (0..600).map(|i| format!("a{i:0>119}")).collect();
        let reg = Registered::register(&run, &agents, None, None)
            .unwrap()
            .unwrap();
        let path = run.join("supervisors").join(format!("{}.json", reg.id()));
        assert!(fs::metadata(&path).unwrap().len() > 64 * 1024);
        let (found, problems) = list(&run).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(found.len(), 1);
        assert!(found[0].live);
    }

    #[test]
    fn the_record_carries_this_processs_counts_and_a_refresh_rewrites_them() {
        let (_scratch, run) = run_dir();
        let reg = Registered::register(&run, &["alice".into()], None, None)
            .unwrap()
            .unwrap();
        let first = list(&run).unwrap().0[0]
            .record
            .counts
            .clone()
            .expect("counts");
        assert_eq!(first.schema, COUNTS_SCHEMA);
        assert!(first.since_ms <= first.at_ms);
        mdkg_git::children::count_start(mdkg_git::children::Kind::Harness, true);
        std::thread::sleep(std::time::Duration::from_millis(5));
        reg.refresh_counts().unwrap();
        let next = list(&run).unwrap().0[0]
            .record
            .counts
            .clone()
            .expect("counts");
        assert_eq!(next.since_ms, first.since_ms);
        assert!(next.at_ms > first.at_ms);
        assert!(next.spawns.harness.started > first.spawns.harness.started);
        // An older build's record has none, and still reads.
        let path = run.join(format!("supervisors/{}.json", reg.id()));
        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        old.as_object_mut().unwrap().remove("counts");
        fs::write(&path, old.to_string()).unwrap();
        assert!(list(&run).unwrap().0[0].record.counts.is_none());
    }

    #[test]
    fn a_registered_supervisor_is_live_and_its_states_are_read_back() {
        let (_scratch, run) = run_dir();
        let agents = vec!["alice".to_string(), "bob".to_string()];
        let reg = Registered::register(&run, &agents, None, None)
            .unwrap()
            .unwrap();
        reg.set("alice", AgentState::Running).unwrap();
        let (found, problems) = list(&run).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(found.len(), 1);
        assert!(found[0].live);
        assert_eq!(found[0].record.supervisor_id, reg.id());
        assert_eq!(found[0].record.agents["alice"], AgentState::Running);
        let (record, state) = running(&found, "bob").unwrap();
        assert_eq!(record.pid, std::process::id());
        assert_eq!(state, AgentState::Idle);
        assert!(running(&found, "carol").is_none());
        // Stopped is final.
        reg.set("bob", AgentState::Stopped).unwrap();
        reg.set("bob", AgentState::Running).unwrap();
        assert_eq!(reg.stopped(), vec!["bob".to_string()]);
        drop(reg);
        assert!(list(&run).unwrap().0.is_empty());
    }

    /// Leaves `reg`'s files as a crash would: lock released, and the
    /// record naming a process that's gone (a reused pid, here).
    fn crash(reg: Registered) {
        let mut record = reg.record.lock().unwrap().clone();
        record.pid_started_at = Some("Thu Jan  1 00:00:00 1970".into());
        record.pid_start_token = None;
        reg.write(&mut record).unwrap();
        reg.lock.unlock().unwrap();
        std::mem::forget(reg);
    }

    #[test]
    fn a_record_whose_lock_is_free_is_stale_and_the_next_supervisor_prunes_it() {
        let (_scratch, run) = run_dir();
        let reg = Registered::register(&run, &["alice".into()], None, None)
            .unwrap()
            .unwrap();
        let id = reg.id();
        crash(reg);
        let (found, _) = list(&run).unwrap();
        assert_eq!(found.len(), 1);
        assert!(!found[0].live);
        assert!(running(&found, "alice").is_none());
        let next = Registered::register(&run, &["alice".into()], None, None)
            .unwrap()
            .unwrap();
        let (found, _) = list(&run).unwrap();
        assert_eq!(found.len(), 1);
        assert_ne!(found[0].record.supervisor_id, id);
        drop(next);
    }

    #[test]
    fn re_execing_matches_a_collapsed_record_to_a_padded_start() {
        let collapsed = "Tue Dec 1 00:00:00 2026";
        let padded = "Tue Dec  1 00:00:00 2026";
        assert_ne!(collapsed, padded);
        let record: Record = serde_json::from_value(serde_json::json!({
            "schema": SCHEMA,
            "supervisor_id": "0190f9c6-0000-7000-8000-000000000000",
            "pid": 42,
            "pid_started_at": collapsed,
            "started_ms": 0,
            "agents": {}
        }))
        .unwrap();
        let live = re_execing(&record, |pid| {
            assert_eq!(pid, 42);
            Ok(Some(ProcessStart {
                text: padded.into(),
                token: StartToken {
                    native: 123,
                    boot_id: None,
                },
            }))
        });
        assert_eq!(live, Some(true));
    }

    #[test]
    fn near_supervisor_start_prevents_pruning() {
        use crate::turn::index;
        let one_second = cfg!(target_os = "linux");
        for (observed, recorded_token, expected) in [
            (Some("Tue Dec 1 00:00:00 2026"), None, true),
            (Some("Tue Dec 1 00:00:01 2026"), None, one_second),
            (Some("Tue Dec 1 00:00:02 2026"), None, false),
            (Some("Tue Dec 1 00:00:01 2026"), Some(123), true),
            (Some("Tue Dec 1 00:00:01 2026"), Some(122), false),
            (None, None, false),
        ] {
            let (_scratch, run) = run_dir();
            let reg = Registered::register(&run, &[], None, None)
                .unwrap()
                .unwrap();
            let mut record = reg.record.lock().unwrap().clone();
            record.pid = 42;
            record.pid_started_at = Some("Tue Dec  1 00:00:00 2026".into());
            record.pid_start_token = recorded_token.map(|native| StartToken {
                native,
                boot_id: Some("boot".into()),
            });
            record.agents.insert("a".into(), AgentState::Running);
            reg.write(&mut record).unwrap();
            reg.lock.unlock().unwrap();
            let started = |pid| {
                assert_eq!(pid, record.pid);
                Ok(observed.map(|text| ProcessStart {
                    text: text.into(),
                    token: StartToken {
                        native: 123,
                        boot_id: Some("boot".into()),
                    },
                }))
            };
            let (found, problems) = list_with(&run, started).unwrap();
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(found[0].live, expected, "{observed:?}");

            // An unlocked supervisor can still own a running turn.
            let index::Line::Start(mut start) = index::tests::start("t1", 1) else {
                unreachable!()
            };
            start.supervisor_id = Some(record.supervisor_id.clone());
            start.pid = record.pid;
            start.pid_started_at.clone_from(&record.pid_started_at);
            start.pid_start_token.clone_from(&record.pid_start_token);
            index::append(&run, "a", &index::Line::Start(start)).unwrap();
            index::finalize_orphans_with(&run, "a", started).unwrap();
            let index = index::read(&run, "a").unwrap();
            assert_eq!(
                index.find("t1").unwrap().end.is_none(),
                expected,
                "{observed:?}"
            );

            let gone = prune(&reg.dir, "", started);
            assert_eq!(gone.is_empty(), expected, "{observed:?}");
            for suffix in ["json", "lock"] {
                assert_eq!(
                    reg.dir
                        .join(format!("{}.{suffix}", record.supervisor_id))
                        .exists(),
                    expected,
                    "{observed:?}"
                );
            }
        }
    }

    #[test]
    fn supervisor_probe_errors_end_orphans_without_pruning() {
        use crate::turn::index;

        for unreadable_lock in [false, true] {
            let (_scratch, run) = run_dir();
            let reg = Registered::register(&run, &["a".into()], None, None)
                .unwrap()
                .unwrap();
            reg.set("a", AgentState::Running).unwrap();
            let record = reg.record.lock().unwrap().clone();
            reg.lock.unlock().unwrap();
            let lock_path = reg.dir.join(format!("{}.lock", reg.id()));
            if unreadable_lock {
                fs::remove_file(&lock_path).unwrap();
                // The lock probe refuses to follow a symlink.
                std::os::unix::fs::symlink("unreadable", &lock_path).unwrap();
                assert_eq!(live_lock(&lock_path), None);
            }

            let index::Line::Start(mut start) = index::tests::start("t1", 1) else {
                unreachable!()
            };
            start.supervisor_id = Some(reg.id());
            start.pid = record.pid;
            start.pid_started_at = Some(record.pid_started_at.unwrap());
            // Exercise reconciliation for another launcher despite using our PID.
            start.host = format!("{}-previous", mdkg_session::host::this_host().unwrap());
            assert!(index::launcher_alive(&start));
            index::append(&run, "a", &index::Line::Start(start)).unwrap();

            let started = |pid| {
                assert!(
                    !unreadable_lock,
                    "the unreadable lock must skip the process probe"
                );
                assert_eq!(pid, record.pid);
                Err(std::io::ErrorKind::PermissionDenied.into())
            };
            index::finalize_orphans_with(&run, "a", started).unwrap();
            let turns = index::read(&run, "a").unwrap();
            assert!(
                turns.find("t1").unwrap().end.is_some(),
                "unreadable_lock={unreadable_lock}"
            );
            assert!(prune(&reg.dir, "", started).is_empty());
            assert!(reg.dir.join(format!("{}.json", reg.id())).is_file());
            assert!(lock_path.symlink_metadata().is_ok());
        }
    }

    #[test]
    fn a_supervisor_in_the_middle_of_a_re_exec_stays_live_and_is_never_pruned() {
        let (_scratch, run) = run_dir();
        let reg = Registered::register(&run, &["alice".into()], None, None)
            .unwrap()
            .unwrap();
        let id = reg.id();
        assert!(reg.record.lock().unwrap().pid_started_at.is_some());
        assert!(reg.record.lock().unwrap().pid_start_token.is_some());
        // As an exec leaves it: files kept, lock closed, the same process.
        reg.lock.unlock().unwrap();
        std::mem::forget(reg);
        let (found, _) = list(&run).unwrap();
        assert!(found[0].live);
        assert_eq!(running(&found, "alice").unwrap().0.supervisor_id, id);
        // Another supervisor starting in that window leaves it alone.
        let other = Registered::register(&run, &["bob".into()], None, None)
            .unwrap()
            .unwrap();
        let (found, _) = list(&run).unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|f| f.live));
        drop(other);
        // A record from before start times were kept reads as before.
        let path = run.join("supervisors").join(format!("{id}.json"));
        let mut record = read_record(&path).unwrap();
        record.pid_started_at = None;
        record.pid_start_token = None;
        super::super::files::replace(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(!list(&run).unwrap().0[0].live);
    }

    #[test]
    fn a_re_exec_keeps_its_id_and_start_time() {
        let (_scratch, run) = run_dir();
        let reg = Registered::register(&run, &["alice".into()], None, None)
            .unwrap()
            .unwrap();
        let id = reg.id();
        let started = reg.record.lock().unwrap().started_ms;
        reg.lock.unlock().unwrap();
        std::mem::forget(reg);
        let value = handoff(&id, &["bob".to_string()]);
        let (inherited, stopped) = parse_inherited(&value, std::process::id()).unwrap();
        assert_eq!(stopped, vec!["bob".to_string()]);
        assert!(parse_inherited(&value, std::process::id() + 1).is_none());
        assert!(parse_inherited("{", std::process::id()).is_none());
        let next = Registered::register(&run, &["alice".into()], None, Some(&inherited))
            .unwrap()
            .unwrap();
        assert_eq!(next.id(), id);
        assert_eq!(next.record.lock().unwrap().started_ms, started);
        let (found, _) = list(&run).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].live);
    }

    /// A supervisor reports the build it recorded at start, not the binary
    /// later installed over it. Status flags it, naming both builds, until
    /// its re-exec onto the new binary records that build. The re-exec
    /// keeps the pid and start time, so `build_since` is what moves.
    #[test]
    fn a_replaced_binary_flags_the_supervisor_until_its_re_exec_records_the_new_build() {
        let build = |commit: &str| Build {
            version: "0.7.5".into(),
            commit: commit.into(),
            dirty: Some(false),
            built: "2026-11-13T00:00:00Z".into(),
        };
        let (old, new) = (build(&"a".repeat(40)), build(&"b".repeat(40)));
        let (_scratch, run) = run_dir();
        let reg = Registered::register(&run, &["alice".into()], Some(old.clone()), None)
            .unwrap()
            .unwrap();
        let id = reg.id();
        let view = || crate::turn::observe::supervisor(&list(&run).unwrap().0, "alice").unwrap();
        let first = view();
        assert_eq!(first.build.as_ref(), Some(&old));
        let since = first.build_since.clone().expect("build_since");
        let mut same = first.clone();
        same.compare_build(&old);
        assert_eq!(same.stale_build, None);
        // The binary on disk is replaced: the build reading the status is
        // the new one, and this supervisor still runs the old.
        let mut replaced = first.clone();
        replaced.compare_build(&new);
        let stale = replaced.stale_build.clone().expect("stale_build");
        assert_eq!((stale.running, stale.current), (old.clone(), new.clone()));
        let json = serde_json::to_value(&replaced).unwrap();
        assert_eq!(json["stale_build"]["running"]["commit"], old.commit);
        assert_eq!(json["stale_build"]["current"]["commit"], new.commit);
        assert!(
            serde_json::to_value(&same)
                .unwrap()
                .get("stale_build")
                .is_none()
        );

        // Its re-exec onto the new binary, as an exec leaves the files.
        std::thread::sleep(std::time::Duration::from_millis(5));
        reg.lock.unlock().unwrap();
        std::mem::forget(reg);
        let next = Registered::register(&run, &["alice".into()], Some(new.clone()), Some(&id))
            .unwrap()
            .unwrap();
        let mut after = view();
        assert_eq!(
            (after.pid, &after.started_at),
            (first.pid, &first.started_at)
        );
        assert_eq!(after.build.as_ref(), Some(&new));
        let moved = after.build_since.clone().expect("build_since");
        assert!(moved > since, "{since} -> {moved}");
        after.compare_build(&new);
        assert_eq!(after.stale_build, None);

        // A gone supervisor's record is never flagged.
        drop(next);
        let reg = Registered::register(&run, &["alice".into()], Some(old.clone()), None)
            .unwrap()
            .unwrap();
        let path = reg.dir.join(format!("{}.json", reg.id()));
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        drop(reg);
        // Its process is gone: the pid now names another process.
        value["pid"] = 1.into();
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let mut gone = view();
        assert_eq!(gone.state, "stale");
        gone.compare_build(&new);
        assert_eq!(gone.stale_build, None);

        // An older build's record has no build_since, and still reads.
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("build_since_ms");
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(view().build_since, None);
    }

    /// A start that waited for a graph writer keeps that on its live
    /// record; a re-exec that gave up at the bound marks the record it left
    /// before its exec, and `agents status`'s supervisor view shows both.
    #[test]
    fn a_sync_wait_and_a_failed_one_are_kept_on_the_record_for_status() {
        let (_scratch, run) = run_dir();
        let reg = Registered::register(&run, &["alice".into()], None, None)
            .unwrap()
            .unwrap();
        let id = reg.id();
        let view = || crate::turn::observe::supervisor(&list(&run).unwrap().0, "alice").unwrap();
        assert!(view().sync_wait.is_none());
        reg.note_sync_waited(3).unwrap();
        assert_eq!(
            view().sync_wait,
            Some(SyncWait {
                waited_s: 3,
                outcome: SyncOutcome::Waited,
                code: None
            })
        );
        // Another process's record (a pid that isn't this one) is left
        // alone, and so is an id with no record.
        note_sync_failed(&run, "0190f9c6-0000-7000-8000-000000000000", 30, "x").unwrap();
        // While this image holds the lock, the failed note can't be written.
        assert!(note_sync_failed(&run, &id, 30, "io.write_failed").is_err());
        // As an exec leaves it: the lock let go, the record kept.
        reg.lock.unlock().unwrap();
        std::mem::forget(reg);
        note_sync_failed(&run, &id, 30, "io.write_failed").unwrap();
        let shown = view().sync_wait.unwrap();
        assert_eq!(shown.outcome, SyncOutcome::Failed);
        assert_eq!(shown.waited_s, 30);
        assert_eq!(shown.code.as_deref(), Some("io.write_failed"));
        let path = run.join("supervisors").join(format!("{id}.json"));
        let mut record = read_record(&path).unwrap();
        record.pid = std::process::id() + 1;
        record.sync_wait = None;
        super::super::files::replace(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        note_sync_failed(&run, &id, 30, "io.write_failed").unwrap();
        assert!(read_record(&path).unwrap().sync_wait.is_none());
    }
}
