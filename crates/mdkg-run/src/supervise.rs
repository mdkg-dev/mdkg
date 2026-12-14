//! `mdkg agents up`: wakes agents on mail and runs their turns under their
//! policies ([`crate::policy`]). One thread per agent;
//! each waits for mail newer than its cursor and runs a turn, one at a
//! time per agent through the agent's turn lease.
//!
//! The loop guard counts each agent's automatic turns per thread in
//! `<run dir>/guard/<agent>.json`, charged by the turn under its lease
//! before the agent starts, whatever the turn's end. A thread past the
//! limit is paused: its
//! mail stays unacked, other threads still run, and it runs again once its
//! oldest counted turn leaves the window, or when a person runs the agent
//! (`mdkg agents up <name> --once`), or clears it (`mdkg agents resume`).

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::mail::LauncherMail;
use crate::policy::{LoopGuard, Policy, Trigger};
use crate::state;
use crate::turn::{self, Outcome, TurnOptions, TurnReport};
use mdkg_format::program::BIN;
use mdkg_session::{error::RunError, mail::Mail, progress::Progress};

mod control;
pub mod events;
mod files;
pub mod progress;
pub mod registry;
pub mod reload;
pub mod retry;
pub mod room;
pub mod stop;
mod watch;
pub use control::{
    Control, End, drain_requested, idle_wait_secs, load_progress, note_store_newer, pause,
    save_progress, stop_requested, supervisor_id, wait_secs,
};
#[cfg(test)]
pub(crate) use control::{bounded_test, recording_pauses, with_agent, with_control};
pub(crate) use control::{note_end, restart_due_now, rung_store, stop_now_requested, supervised};
#[cfg(test)]
pub(crate) use files::Scratch;
pub use watch::{TurnWatch, WatchedOutcome};

/// An agent's loop guard record: each thread's automatic turns, as
/// milliseconds since the epoch, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guard {
    #[serde(default)]
    pub threads: BTreeMap<String, Vec<u64>>,
}

/// Where an agent's guard record is. A folder of its own: the run folder's
/// `*.json` files are agents' states.
pub fn guard_path(dir: &Path, name: &str) -> PathBuf {
    dir.join("guard")
        .join(format!("{}.json", mdkg_session::state::file_name(name)))
}

impl Guard {
    /// The agent's record, for a wake decision only: empty when there's
    /// none or it can't be read. What a turn is admitted by is
    /// [`Guard::read`] and [`Guard::update`].
    pub fn load(dir: &Path, name: &str) -> Self {
        Self::read(dir, name).unwrap_or_default()
    }

    /// The agent's record; empty when there's none, and an error when one
    /// is there but can't be read, so no automatic turn runs on a record
    /// that lost its count.
    pub fn read(dir: &Path, name: &str) -> Result<Self, RunError> {
        let read_error = |e| RunError::io("can't read the loop guard", e);
        let Some(mut file) =
            mdkg_format::fs::open_regular(&guard_path(dir, name)).map_err(read_error)?
        else {
            return Ok(Self::default());
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(read_error)?;
        serde_json::from_slice(&bytes).map_err(|e| {
            RunError::failure(
                mdkg_session::error::CODE_AGENT_FAILED,
                format!("{name}'s loop guard record can't be read: {e}"),
            )
            .with_hint(format!("`{BIN} agents resume {name}` starts it over"))
        })
    }

    /// Changes the agent's record under its lock, so a turn's charge and a
    /// person's clear never lose each other's write. `start_over` ignores a
    /// record that can't be read (`agents resume`).
    pub fn update<R>(
        dir: &Path,
        name: &str,
        start_over: bool,
        f: impl FnOnce(&mut Guard) -> Result<R, RunError>,
    ) -> Result<R, RunError> {
        let path = guard_path(dir, name);
        let folder = path.parent().unwrap_or(dir);
        fs::create_dir_all(folder).map_err(|e| RunError::io("can't write the loop guard", e))?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .map_err(|e| RunError::io("can't lock the loop guard", e))?;
        // No lock, no change: without one a charge and a clear could lose
        // each other's write.
        #[expect(
            clippy::disallowed_methods,
            reason = "serializes updates to the supervisor loop guard"
        )]
        lock.lock()
            .map_err(|e| RunError::io("can't lock the loop guard", e))?;
        let mut guard = match Self::read(dir, name) {
            Ok(g) => g,
            Err(_) if start_over => Self::default(),
            Err(e) => return Err(e),
        };
        let out = f(&mut guard)?;
        guard.save(dir, name)?;
        let _ = lock.unlock();
        Ok(out)
    }

    fn save(&self, dir: &Path, name: &str) -> Result<(), RunError> {
        let path = guard_path(dir, name);
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let text = serde_json::to_vec(self)
            .map_err(|e| RunError::io("can't write the loop guard", std::io::Error::other(e)))?;
        fs::write(&tmp, text).map_err(|e| RunError::io("can't write the loop guard", e))?;
        fs::rename(&tmp, &path).map_err(|e| RunError::io("can't write the loop guard", e))
    }

    /// Drops turns that left the window, and threads with none left.
    fn prune(&mut self, g: &LoopGuard, now_ms: u64) {
        let window = u64::try_from(g.window.as_millis()).unwrap_or(u64::MAX);
        for turns in self.threads.values_mut() {
            turns.retain(|t| now_ms.saturating_sub(*t) < window);
        }
        self.threads.retain(|_, t| !t.is_empty());
    }

    /// The threads the guard pauses now.
    pub fn paused(&self, g: &LoopGuard, now_ms: u64) -> Vec<String> {
        let mut live = self.clone();
        live.prune(g, now_ms);
        live.threads
            .into_iter()
            .filter(|(_, t)| t.len() >= g.turns)
            .map(|(k, _)| k)
            .collect()
    }

    /// How long until a paused thread runs again, the soonest of them.
    pub fn next_cooldown(&self, g: &LoopGuard, now_ms: u64) -> Option<Duration> {
        let window = u64::try_from(g.window.as_millis()).unwrap_or(u64::MAX);
        let mut live = self.clone();
        live.prune(g, now_ms);
        live.threads
            .values()
            .filter(|t| t.len() >= g.turns)
            // The turn that must leave the window for one fewer than the
            // limit to remain.
            .filter_map(|t| t.get(t.len() - g.turns))
            .map(|oldest| Duration::from_millis((oldest + window).saturating_sub(now_ms)))
            .min()
    }

    /// Counts an automatic turn in `thread`.
    pub fn record(&mut self, g: &LoopGuard, thread: &str, now_ms: u64) {
        self.prune(g, now_ms);
        self.threads
            .entry(thread.to_string())
            .or_default()
            .push(now_ms);
    }

    /// Clears a thread (a person ran the agent on it), or every thread.
    pub fn clear(&mut self, thread: Option<&str>) {
        match thread {
            Some(t) => {
                self.threads.remove(t);
            }
            None => self.threads.clear(),
        }
    }
}

/// One agent `agents up` runs.
#[derive(Debug, Clone)]
pub struct Supervised {
    pub name: String,
    pub policy: Policy,
    /// The turn's options, before the policy's limits.
    pub opts: TurnOptions,
}

/// What `agents up` tells its caller, per agent.
#[derive(Debug)]
pub enum Event<'a> {
    Wake(&'a crate::receiver::Report),
    /// A turn ran, or failed.
    Turn(&'a Result<TurnReport, RunError>),
    /// Threads the loop guard paused, with mail waiting, and when the
    /// soonest runs again.
    Paused(&'a [String], Option<Duration>),
    /// The agent isn't woken (`trigger: manual`).
    Manual,
    /// A wait or a check failed; the agent tries again shortly.
    Trouble(&'a RunError),
    /// `agents stop` drained the agent: it admits no more turns.
    Stopped,
}

/// An idle wait's length when `agents up` is given no `--wait`: no
/// deadline anyone sees. An idle supervisor wakes for mail, a stop, a
/// lifecycle event, or a retry or cooldown it set itself, and takes no
/// timed wake; the wait is renewed once a week.
pub const NO_DEADLINE_SECS: u64 = 7 * 86_400;

/// How `agents up` runs.
#[derive(Debug, Clone)]
pub struct Up {
    /// How long each wait lasts before it starts again, in seconds:
    /// `agents up --wait`, else [`NO_DEADLINE_SECS`] (an idle wait ends only
    /// for mail, a stop, or a retry or cooldown that comes due).
    pub wait_secs: u64,
    /// Stop each agent after this many turns.
    pub max_turns: Option<u64>,
    /// Run what's waiting, then stop, rather than wait for more.
    pub once: bool,
    /// The pause after trouble (a lease held elsewhere, a failing wait).
    pub pause: Duration,
    /// Each agent's first turn starts a new session.
    pub fresh: bool,
}

/// At most `cap` turns at once across the agents.
struct Slots {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Slots {
    fn take(&self) -> Option<Slot<'_>> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            if stop_requested() {
                return None;
            }
            free = self
                .freed
                .wait_timeout(free, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if stop_requested() {
            return None;
        }
        *free -= 1;
        Some(Slot(self))
    }

    fn give(&self) {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        *free += 1;
        self.freed.notify_one();
    }
}

/// Return capacity on every exit, including unwinding from a failed worker.
struct Slot<'a>(&'a Slots);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.give();
    }
}

/// The cap on turns at once: the smallest `concurrency` any agent's policy
/// sets (in 0.7.0 one cap for the supervisor), or none.
pub fn cap(agents: &[Supervised]) -> Option<usize> {
    agents.iter().filter_map(|a| a.policy.concurrency).min()
}

/// Runs every agent until each stops (`once`, `max_turns`) or forever.
/// `mail` makes each agent's own mail client, by its name. Returns the turns run per
/// agent, in order. A policy naming a later kind refuses the whole run
/// before anything starts.
///
/// A worker panic drains its siblings and returns an error. Ordinary turn
/// errors retain their retry policy. This entry point does not yet adopt the
/// durable turn bridge. CLI launchers use [`up_durable`], which drains on
/// persistence/protocol errors as well as worker panics.
pub fn up<M: LauncherMail>(
    mail: &(dyn Fn(&str) -> M + Sync),
    dir: &Path,
    agents: &[Supervised],
    how: &Up,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
) -> Result<Vec<u64>, RunError> {
    up_inner(mail, dir, agents, how, on, None, None)
}

/// A watch that can drain between turns. The caller requests stop, waits for
/// this function to join every worker, then may replace its own process.
pub fn up_controlled<M: LauncherMail>(
    mail: &(dyn Fn(&str) -> M + Sync),
    dir: &Path,
    agents: &[Supervised],
    how: &Up,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
    control: &Control,
) -> Result<Vec<u64>, RunError> {
    up_inner(mail, dir, agents, how, on, Some(control), None)
}

/// Run with one started, watch-long progress lock per selected agent. A fatal
/// progress error drains every sibling before returning; it never permits exec.
#[allow(clippy::too_many_arguments)]
pub fn up_durable<M: LauncherMail>(
    mail: &(dyn Fn(&str) -> M + Sync),
    dir: &Path,
    agents: &[Supervised],
    how: &Up,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
    control: &Control,
    saved: &mut [progress::Locked],
) -> Result<Vec<u64>, RunError> {
    if saved.len() != agents.len() {
        return Err(RunError::failure(
            "run.progress_invalid",
            "progress/agent count mismatch",
        ));
    }
    for (a, saved) in agents.iter().zip(saved.iter()) {
        let record = saved.record().ok_or_else(|| {
            RunError::failure(
                "run.progress_invalid",
                "supervisor progress has not started",
            )
        })?;
        record.require_ready()?;
        if record.agent != a.name || record.finished {
            return Err(RunError::failure(
                "run.progress_invalid",
                "progress/agent mismatch",
            ));
        }
    }
    up_inner(mail, dir, agents, how, on, Some(control), Some(saved))
}

#[allow(clippy::too_many_arguments)]
fn up_inner<M: LauncherMail>(
    mail: &(dyn Fn(&str) -> M + Sync),
    dir: &Path,
    agents: &[Supervised],
    how: &Up,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
    control: Option<&Control>,
    saved: Option<&mut [progress::Locked]>,
) -> Result<Vec<u64>, RunError> {
    for a in agents {
        a.policy.check_supported(&a.name)?;
    }
    // A wrong MDKG_SPAWN_LIMIT is refused before any agent starts.
    crate::spawn_guard::Limits::configured()?;
    // Even callers that don't watch a binary must stop siblings after a
    // panic. Catch inside each worker, before an ordered join can wait on a
    // different worker's idle loop. Do not expose panic payloads as diagnostics.
    let local_control = Control::default();
    let control = control.unwrap_or(&local_control);
    let slots = cap(agents).map(|n| Slots {
        free: Mutex::new(n),
        freed: Condvar::new(),
    });
    let records: Vec<Option<&mut progress::Locked>> = match saved {
        Some(records) => records.iter_mut().map(Some).collect(),
        None => agents.iter().map(|_| None).collect(),
    };
    let ran: Vec<Result<u64, RunError>> = std::thread::scope(|s| {
        let handles: Vec<_> = agents
            .iter()
            .zip(records)
            .map(|(a, saved)| {
                let slots = slots.as_ref();
                s.spawn(move || {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        control::with_control(Some(control), || {
                            control::with_agent(&a.name, || {
                                let mut saved = saved;
                                let mut m = mail(&a.name);
                                let ran = supervise(
                                    &mut m,
                                    dir,
                                    a,
                                    how,
                                    slots,
                                    on,
                                    saved.as_deref_mut(),
                                )?;
                                if control::drain_requested() {
                                    drained(dir, &a.name, control, saved, on)?;
                                }
                                Ok::<u64, RunError>(ran)
                            })
                        })
                    })) {
                        Ok(result) => {
                            if let Err(error) = &result {
                                faulted(control, &a.name, error);
                                control.fail(error.clone());
                            }
                            result
                        }
                        Err(_) => {
                            let error = worker_panicked(&a.name);
                            faulted(control, &a.name, &error);
                            control.fail(error.clone());
                            Err(error)
                        }
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .zip(agents)
            .map(|(h, a)| {
                h.join().unwrap_or_else(|_| {
                    let error = worker_panicked(&a.name);
                    faulted(control, &a.name, &error);
                    control.fail(error.clone());
                    Err(error)
                })
            })
            .collect()
    });
    if let Some(error) = control.failure() {
        return Err(error);
    }
    ran.into_iter().collect()
}

/// `agents stop` drained `name` and its worker returned at a loop
/// boundary, with no turn in flight: finish its watch and give up its
/// progress lock, so it can be started again while this supervisor runs
/// its other agents; then remove the request and mark it stopped.
fn drained(
    dir: &Path,
    name: &str,
    control: &Control,
    saved: Option<&mut progress::Locked>,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
) -> Result<(), RunError> {
    // Its `draining` was recorded by `agents stop` when it asked; this is
    // the end of it (`exited: drained`, then `stopped`).
    // Recorded under the progress lock, before it's released, naming its
    // watch. Best effort: a warning.
    if let Some(supervisor) = control.supervisor()
        && let Some(held) = saved.as_deref()
        && let Err(e) = registry::record_exit(
            supervisor.run_dir(),
            &supervisor.id(),
            held,
            registry::ExitReason::Drained,
            None,
        )
    {
        eprintln!(
            "warning: can't record that {} was drained: {}",
            mdkg_session::digest::terminal_safe(name),
            mdkg_session::digest::terminal_safe(&e.message)
        );
    }
    if let Some(saved) = saved {
        saved.release()?;
    }
    stop::remove(dir, name)?;
    if let Some(supervisor) = control.supervisor() {
        supervisor.set(name, registry::AgentState::Stopped)?;
    }
    on(name, Event::Stopped);
    Ok(())
}

fn worker_panicked(name: &str) -> RunError {
    RunError::failure(
        "run.agent_failed",
        format!("{name}'s supervisor worker panicked; execution stopped"),
    )
}

/// Failure delays are independent of mail arrival and the idle wait cadence.
/// A supervisor keeps two streaks: turn failures, which successful turns
/// reset and a successful mail read does not, and mail errors, which a
/// successful mail read resets, so sparse transient errors between good
/// reads stay at the first delay.
#[derive(Debug, Default)]
pub(crate) struct FailureBackoff(u32);

impl FailureBackoff {
    pub(crate) fn failed(&mut self) -> Duration {
        let delay = Duration::from_secs(30u64.saturating_mul(1u64 << self.0.min(4)))
            .min(Duration::from_secs(300));
        self.0 = self.0.saturating_add(1);
        delay
    }

    pub(crate) fn succeeded(&mut self) {
        self.0 = 0;
    }

    /// Resumed-session capacity failures have a bounded fresh-session recovery
    /// path. Delay only if that recovery also fails; other errors still back off.
    fn after_turn(
        &mut self,
        result: &Result<TurnReport, RunError>,
        fresh: bool,
    ) -> Option<Duration> {
        match result {
            Err(e) if !fresh && turn::at_capacity(e) => None,
            Err(_) => Some(self.failed()),
            Ok(r) if r.outcome == Outcome::Idle => None,
            Ok(_) => {
                self.succeeded();
                None
            }
        }
    }
}

/// The pause after the loop's own mail calls fail (its inbox peek, its
/// wait): 5 s, doubling to a minute, and back to 5 s once one answers.
/// A store busy through a restart of every supervisor makes those calls
/// time out; once it's free the loop is reading mail again within a
/// minute, and the failures never charge the turn backoff, which only a
/// non-idle turn resets.
#[derive(Debug, Default)]
pub(crate) struct MailBackoff(u32);

impl MailBackoff {
    pub(crate) fn failed(&mut self) -> Duration {
        let delay =
            Duration::from_secs(5u64.saturating_mul(1u64 << self.0.min(4))).min(MAIL_BACKOFF_MOST);
        self.0 = self.0.saturating_add(1);
        delay
    }

    pub(crate) fn succeeded(&mut self) {
        self.0 = 0;
    }
}

/// The longest [`MailBackoff`] pause.
pub(crate) const MAIL_BACKOFF_MOST: Duration = Duration::from_secs(60);

/// One agent's loop; returns the turns it ran.
#[allow(clippy::too_many_arguments)]
fn supervise(
    mail: &mut dyn LauncherMail,
    dir: &Path,
    a: &Supervised,
    how: &Up,
    slots: Option<&Slots>,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
    mut saved: Option<&mut progress::Locked>,
) -> Result<u64, RunError> {
    let name = a.name.as_str();
    if a.policy.trigger == Trigger::Manual {
        on(name, Event::Manual);
        note_end(End::Manual);
        return Ok(0);
    }
    if let Some(root) = a.opts.graph_root.as_deref() {
        match crate::receiver::mode(root, dir, name) {
            Ok(crate::receiver::Mode::Interactive) => {
                return match saved {
                    Some(saved) => crate::receiver::supervise_durable(mail, dir, a, how, on, saved),
                    None => Ok(crate::receiver::supervise(mail, dir, a, how, on)),
                };
            }
            Ok(crate::receiver::Mode::Headless) => (),
            Err(e) => {
                on(name, Event::Trouble(&e));
                return Ok(0);
            }
        }
    }
    let progress = saved
        .as_ref()
        .and_then(|s| s.record())
        .map_or_else(|| load_progress(name), |r| r.progress);
    let mut ran = progress.ran;
    let mut check_inbox = progress.check_inbox;
    // Mail at or below this is seen, and waits for a paused thread or a
    // person; newer mail wakes the agent.
    let mut seen: Option<u64> = progress.seen;
    let mut capacity = Capacity::load(dir, name);
    let mut failures = FailureBackoff::default();
    let mut mail_failures = MailBackoff::default();
    // `retry: backoff`: a failed turn's pending retry (supervise::retry),
    // as this agent's last supervisor kept it, so a restart keeps its time,
    // cause and gate. `kept` is what its file holds; a change is written
    // at the loop's top, and right after a failed turn plans one. Another
    // policy clears a kept one; `--once` never retries and leaves it.
    let backoff = matches!(a.policy.retry, crate::policy::Retry::Backoff(_)) && !how.once;
    let mut kept = if how.once {
        retry::Retry::default()
    } else {
        retry::load(dir, name)
    };
    let mut pending = if backoff {
        kept.clone()
    } else {
        retry::Retry::default()
    };
    // The next turn is this agent's login's retry probe (retry::gate).
    let mut probing = false;
    let opts = TurnOptions {
        limit: a.policy.batch_max(),
        digest_budget: match a.policy.shape {
            crate::policy::Shape::Digest { budget } => Some(budget),
            _ => None,
        },
        timeout: a.policy.timeout.or(a.opts.timeout),
        ..a.opts.clone()
    };
    // Re-execed by a reload, its agent resumes its work once with no new
    // mail while it holds a lease on a graph node (its task); decided here
    // once, so nothing new waits or polls. A lease read that fails is read
    // again at the next inbox look, and the resume waits until a turn is
    // admitted. A stop never resumes: a re-exec leaves out the agents
    // `agents stop` drained, and the loop asks for a stop before any turn.
    let mut restart = Restarted::from(saved.as_ref().and_then(|s| s.restarted()));
    if let Err(e) = restart.decide(mail, name) {
        on(name, Event::Trouble(&e));
    }
    if restart.waits() {
        check_inbox = true;
    }
    loop {
        let current = Progress {
            ran,
            seen,
            check_inbox,
        };
        checkpoint(saved.as_deref_mut(), current)?;
        save_progress(name, current);
        if pending != kept {
            retry::store(dir, name, &pending);
            kept = pending.clone();
        }
        record_state(name, registry::AgentState::Idle, on);
        // A lease the last turn couldn't give back goes now, before this
        // supervisor waits or ends, and is tried again while it waits
        // (friction 148).
        let left = turn::release_left(mail, dir, name).unwrap_or_else(|e| {
            on(name, Event::Trouble(&e));
            true
        });
        if stop_requested() {
            return Ok(ran);
        }
        if how.max_turns.is_some_and(|m| ran >= m) {
            note_end(End::Cap);
            return Ok(ran);
        }
        let agent = match mdkg_session::state::load::<state::AgentState>(dir, name) {
            Ok(Some(agent)) => agent,
            Ok(None) => {
                on(
                    name,
                    Event::Trouble(&RunError::usage(
                        mdkg_session::error::CODE_UNKNOWN_AGENT,
                        format!("no agent named {name}"),
                    )),
                );
                note_end(End::UnknownAgent);
                return Ok(ran);
            }
            Err(e) => {
                on(name, Event::Trouble(&e));
                pause(failures.failed().max(how.pause));
                continue;
            }
        };
        let now = mdkg_format::time::now_ms();
        let guard = Guard::load(dir, name);
        let paused = a
            .policy
            .loop_guard
            .map(|g| guard.paused(&g, now))
            .unwrap_or_default();
        let cooldown = a
            .policy
            .loop_guard
            .and_then(|g| guard.next_cooldown(&g, now));
        if check_inbox {
            let inbox = turn::peek_for(
                mail,
                name,
                &paused,
                opts.digest_budget.is_some(),
                opts.wake_kinds.as_deref(),
            )
            .and_then(|i| {
                // Live mail starts its own turn, which goes on with the work.
                if !i.live {
                    restart.decide(mail, name)?;
                }
                Ok(i)
            });
            let inbox = match inbox {
                Ok(i) => {
                    mail_failures.succeeded();
                    i
                }
                Err(e) => {
                    on(name, Event::Trouble(&e));
                    if how.once {
                        return Ok(ran);
                    }
                    pause(mail_failures.failed().max(how.pause));
                    continue;
                }
            };
            let resumed = if inbox.live {
                None
            } else {
                restart.pending().cloned()
            };
            if !inbox.live {
                // Nothing left to retry: its mail was answered or paused.
                // A gated retry leaves its login's gate.
                let gated = pending.cause().is_some_and(retry::gated);
                pending.take();
                if std::mem::take(&mut probing) || gated {
                    retry::left(dir, &turn::limit::login(agent.spec.harness), name);
                }
                if resumed.is_none() {
                    if !inbox.paused.is_empty() {
                        on(name, Event::Paused(&inbox.paused, cooldown));
                    }
                    seen = inbox.cursor.max(seen);
                    check_inbox = false;
                    continue;
                }
            }
            let mut agent = agent;
            let mut turn_opts = TurnOptions {
                require_headless: a.opts.graph_root.is_some(),
                // A resumed turn drops mail that doesn't wake its agent,
                // as a mail turn does: its prompt starts it, and a note or
                // notice waiting doesn't become its conversation.
                mail_triggered: true,
                loop_guard: a.policy.loop_guard,
                ..opts.clone()
            };
            // This turn is the pending retry, if one waits: after a context
            // or memory limit, it's told to narrow its scope. A path below
            // that loops again without a turn puts it back (`untaken`), so
            // the retry, its time and its narrowing note aren't lost.
            let untaken = pending.clone();
            // A gated retry that newer mail runs before its login's gate
            // released it leaves the gate (a released one already has).
            if !probing && pending.cause().is_some_and(retry::gated) {
                retry::left(dir, &turn::limit::login(agent.spec.harness), name);
            }
            if let Some(Some(cause)) = pending.take() {
                let note = retry::narrow_note(cause);
                turn_opts.instructions = Some(match turn_opts.instructions.take() {
                    Some(i) => format!("{i}\n\n{note}"),
                    None => note,
                });
            }
            if let Some(resumed) = &resumed {
                turn_opts.task = Some(resumed.prompt(opts.task.as_deref()));
                turn_opts.cause = Some(resumed.cause());
            }
            let capacity_fresh = capacity.fresh_next();
            let rotation = how.fresh && ran == 0;
            turn_opts.flags.fresh = rotation || capacity_fresh;
            turn_opts.fresh_reason = if rotation {
                Some(turn::session::ROTATION)
            } else if capacity_fresh {
                Some(turn::session::CAPACITY)
            } else {
                None
            };
            let permit = match slots {
                Some(s) => match s.take() {
                    Some(permit) => Some(permit),
                    None => return Ok(ran),
                },
                None => None,
            };
            match control::admit_turn() {
                control::Admit::Yes => (),
                control::Admit::Stop => return Ok(ran),
                control::Admit::Unreadable(e) => {
                    // The mail stays unread; it starts its turn once the
                    // definitions read again.
                    drop(permit);
                    pending = untaken;
                    on(name, Event::Trouble(&e));
                    if how.once {
                        return Ok(ran);
                    }
                    pause(failures.failed().max(how.pause));
                    continue;
                }
            }
            let number = agent.turns.saturating_add(1);
            // The turn's id, minted here so its lifecycle start names it:
            // admission gives the turn this id instead of minting one.
            let turn_id = uuid::Uuid::now_v7().to_string();
            turn_opts.turn_id = Some(turn_id.clone());
            turn_opts.turn_indexed = Default::default();
            record_state_at(
                name,
                registry::AgentState::Running,
                Some(number),
                turn_opts.cause,
                Some(&turn_id),
                on,
            );
            let durable = saved.is_some();
            let result = if let Some(saved) = saved.as_deref_mut() {
                let watch = TurnWatch::new(saved, inbox.cursor)?;
                match turn::turn_watched(mail, dir, &mut agent, &turn_opts, watch)? {
                    WatchedOutcome::Unclaimed(error) => {
                        drop(permit);
                        pending = untaken;
                        on(name, Event::Trouble(&error));
                        if how.once {
                            return Ok(ran);
                        }
                        pause(failures.failed().max(how.pause));
                        continue;
                    }
                    WatchedOutcome::Completed { result, progress } => {
                        ran = progress.ran;
                        seen = progress.seen;
                        check_inbox = progress.check_inbox;
                        *result
                    }
                }
            } else {
                turn::turn(mail, dir, &mut agent, &turn_opts)
            };
            drop(permit);
            // A lease held elsewhere (a person's `run`, an install): not a
            // turn, tried again shortly.
            if let Err(e) = &result
                && e.code == "coord.lease_held"
            {
                pending = untaken;
                on(name, Event::Trouble(e));
                if how.once {
                    return Ok(ran);
                }
                pause(failures.failed().max(how.pause));
                continue;
            }
            // Admitted: a resume pending since a restart is spent, whether
            // it or newer mail started this turn.
            restart.admitted();
            // A turn that ended holding a task it didn't hold when it began
            // starts the next turn on it at once, with no mail: the turn's
            // end is the event, so nothing waits or
            // polls, and one claim queues one turn. A new task starts in a
            // fresh session (turn::session).
            let queued = restart.claimed(match &result {
                Ok(report) => &report.claimed,
                Err(_) => &[],
            });
            // The turn charged the guard itself, under its lease, before
            // the agent started.
            on(name, Event::Turn(&result));
            let indexed = turn_opts
                .turn_indexed
                .load(std::sync::atomic::Ordering::SeqCst);
            turn_ended(&result, number, indexed.then_some(turn_id.as_str()));
            note_admission(mail, dir, &agent, &result, on);
            capacity.after(&result, capacity_fresh);
            if let Err(e) = capacity.save(dir, name) {
                on(name, Event::Trouble(&e));
            }
            // The retry is planned from the failure's time, before the
            // pause below, and kept at once: a supervisor that ends during
            // the pause still has it when it starts again.
            if let crate::policy::Retry::Backoff(schedule) = &a.policy.retry
                && backoff
            {
                plan_retry(&mut pending, schedule, &result, dir, &agent, number);
                if pending != kept {
                    retry::store(dir, name, &pending);
                    kept = pending.clone();
                }
            }
            // Pause even if newer mail is already queued. A missing login
            // or repeatedly failing turn must not retry on every wake, while
            // resumed-session capacity recovery can reach its fresh turn promptly.
            if let Some(delay) = failures.after_turn(&result, turn_opts.flags.fresh)
                && !how.once
            {
                pause(delay.max(how.pause));
            }
            if std::mem::take(&mut probing) {
                let ok = matches!(&result, Ok(r) if r.outcome != Outcome::Idle);
                retry::ended(
                    dir,
                    &turn::limit::login(agent.spec.harness),
                    name,
                    ok,
                    mdkg_format::time::now_ms(),
                );
            }
            if queued {
                check_inbox = true;
            }
            if durable {
                continue;
            }
            if !matches!(&result, Ok(r) if r.outcome == Outcome::Idle) {
                ran += 1;
            }
            // retry `none`: a failed turn's mail waits for the next
            // trigger, mail newer than any it could have been shown, even
            // when it failed before the agent's cursor moved. An idle turn
            // that set mail aside (launcher notes, mail no reply could
            // reach) made progress, so the inbox is looked at again at once
            // until nothing more goes (review of 3a9bddd); one that changed
            // nothing waits, so it never loops.
            let idle_stuck = matches!(&result, Ok(r) if r.outcome == Outcome::Idle
                && r.launcher_notes.is_empty()
                && r.not_answered.is_empty());
            check_inbox = result.is_ok() && !idle_stuck;
            if !check_inbox {
                seen = inbox.cursor.max(seen);
            }
            continue;
        }
        if how.once {
            return Ok(ran);
        }
        let after = agent.cursor.max(seen);
        // The floor, unless a cooldown ends sooner: a paused thread resumes
        // within a second of its deadline.
        let due = pending.until_due(mdkg_format::time::now_ms());
        let wait = idle_wait_secs(
            how.wait_secs,
            match (cooldown, due) {
                (Some(c), Some(d)) => Some(c.min(d)),
                (c, d) => c.or(d),
            },
        );
        let wait = if left {
            wait.min(turn::RELEASE_RETRY_SECS)
        } else {
            wait
        };
        let waited = if opts.digest_budget.is_some() {
            mail.wait_digest(name, after, wait)
        } else {
            mail.wait(name, after, wait)
        };
        match waited {
            Ok(found) => {
                mail_failures.succeeded();
                // Timed out: a cooled-down thread may run now, or a
                // failed turn's retry is due, when its login's gate lets
                // it run (one probe per login; the rest spaced out).
                let now = mdkg_format::time::now_ms();
                let retry_now = pending.is_due(now)
                    && match pending.cause().filter(|c| retry::gated(*c)) {
                        None => true,
                        Some(_) => {
                            let login = turn::limit::login(agent.spec.harness);
                            match retry::gate(dir, &login, name, now) {
                                retry::Gate::Go { probe } => {
                                    probing = probe;
                                    true
                                }
                                retry::Gate::Wait { at_ms } => {
                                    pending.defer(at_ms);
                                    false
                                }
                            }
                        }
                    };
                check_inbox = found.is_some() || cooldown.is_some() || retry_now;
            }
            Err(e) => {
                on(name, Event::Trouble(&e));
                pause(mail_failures.failed().max(how.pause));
            }
        }
    }
}

/// Plans a failed turn's retry under `retry: backoff`, and records it as a
/// lifecycle event; a turn that did something starts the schedule over.
fn plan_retry(
    pending: &mut retry::Retry,
    schedule: &crate::policy::Backoff,
    result: &Result<TurnReport, RunError>,
    dir: &Path,
    agent: &state::AgentState,
    number: u64,
) {
    let e = match result {
        Ok(r) if r.outcome == Outcome::Idle => return,
        Ok(_) => {
            pending.succeeded();
            return;
        }
        Err(e) => e,
    };
    let cause = mdkg_session::cause::of(e);
    let now = mdkg_format::time::now_ms();
    let reset = (cause == mdkg_session::cause::Cause::Cap)
        .then(|| limit_reset_ms(dir, agent.spec.harness))
        .flatten();
    let plan = pending.failed(schedule, cause, now, reset);
    let (kind, reason, at) = match plan {
        retry::Plan::At { at_ms, narrow } => (
            events::Kind::RetryScheduled,
            if narrow {
                "narrow_scope"
            } else {
                cause.as_str()
            },
            Some(at_ms),
        ),
        retry::Plan::NeedsPerson => (events::Kind::NeedsPerson, cause.as_str(), None),
        retry::Plan::Never => return,
    };
    control::note_event(
        kind,
        events::Note {
            turn: Some(number),
            reason: Some(reason),
            cause: Some(cause),
            retry_at_ms: at,
            ..events::Note::default()
        },
    );
}

/// When harness `h`'s login's usage limit resets, from the reading kept
/// when the limit last refused a turn; none when it didn't say.
fn limit_reset_ms(dir: &Path, h: mdkg_session::Harness) -> Option<u64> {
    let login = turn::limit::login(h);
    let (kept, _) = turn::limit::kept(dir);
    kept.into_iter()
        .find(|k| k.login == login && k.reached)?
        .reading
        .reset_at
        .as_deref()
        .and_then(mdkg_format::time::parse_rfc3339_ms)
}

/// A wake refused at admission the same way every time (a worker's
/// worktree on another branch) is recorded for `agents status`, and its
/// series' first wake sends one fault to `reports_to`. A turn past
/// admission ends the series (`admission_passed`). Neither ever stops the
/// agent.
///
/// The fault goes first and the record after it, so a series is recorded
/// only once its fault is delivered (kept as a pending file and sent again
/// at a loop boundary when the send fails): if that step fails or the
/// process stops between the two, the next wake starts the series again,
/// under the same fault id. A refusal with another code ends the previous
/// series' fault first, so that code's next series gets a new id.
pub(crate) fn note_admission(
    mail: &mut dyn LauncherMail,
    dir: &Path,
    agent: &state::AgentState,
    result: &Result<TurnReport, RunError>,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
) {
    let name = agent.spec.name.as_str();
    let Err(e) = result else { return };
    if !crate::fault::admission_refusal(&e.code) {
        return;
    }
    let now = mdkg_format::time::now_ms();
    let prior = state::read_refusal(dir, name);
    let same = prior.as_ref().filter(|p| p.code == e.code);
    if same.is_none() {
        if prior.is_some()
            && let Err(err) = crate::fault::admission_admitted(mail, dir, name)
        {
            on(name, Event::Trouble(&err));
            return;
        }
        match crate::fault::admission_refused(mail, dir, agent, &e.code, e.hint.as_deref()) {
            Ok(done) => {
                if let Some(err) = done.send_error {
                    on(name, Event::Trouble(&err));
                }
            }
            Err(err) => {
                on(name, Event::Trouble(&err));
                return;
            }
        }
    }
    let refusal = state::Refusal {
        code: e.code.clone(),
        message: e.message.clone(),
        hint: e.hint.clone(),
        since_ms: same.map_or(now, |p| p.since_ms),
        at_ms: now,
        count: same.map_or(1, |p| p.count.saturating_add(1)),
    };
    if let Err(err) = state::write_refusal(dir, name, &refusal) {
        on(
            name,
            Event::Trouble(&RunError::io("can't record a refused wake", err)),
        );
    }
}

/// Ends `name`'s series of refused wakes once a turn passes admission,
/// whether the turn then succeeds or fails: its fault cleared first, then
/// the record, so a clear that fails keeps the record and the next
/// admitted turn tries again. No series recorded is a no-op.
pub(crate) fn admission_passed(
    mail: &mut dyn Mail,
    dir: &Path,
    name: &str,
) -> Result<(), RunError> {
    if state::read_refusal(dir, name).is_none() {
        return Ok(());
    }
    crate::fault::admission_admitted(mail, dir, name)?;
    state::clear_refusal(dir, name);
    Ok(())
}

/// The supervisor's record is for readers; failing to write it never stops
/// the agent.
fn record_state(name: &str, state: registry::AgentState, on: &(dyn Fn(&str, Event<'_>) + Sync)) {
    record_state_at(name, state, None, None, None, on);
}

/// [`record_state`], naming the turn a `running` state starts (its number
/// and its id), and why it started with no mail (`reason`), if it did.
fn record_state_at(
    name: &str,
    state: registry::AgentState,
    turn: Option<u64>,
    reason: Option<&str>,
    turn_id: Option<&str>,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
) {
    if let Err(e) = control::set_state_for(state, turn, reason, turn_id) {
        on(name, Event::Trouble(&e));
    }
}

/// How many failed node-lease reads a restarted supervisor makes before
/// its agent waits for mail instead: the start's, then one per inbox look
/// on the mail backoff (5, 10, 20 and 40 s), about 75 s in all.
const RESTART_READS: u32 = 5;

/// Whether the agent's next turn starts with no new mail: once after its
/// supervisor restarted while it held a node, or once after a turn that
/// claimed a task.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Restarted {
    /// Not restarted, or decided with no node held, or spent by an
    /// admitted turn.
    No,
    /// Restarted, and its lease read has failed this many times.
    Undecided(reload::Restart, u32),
    /// The resumed turn, until a turn is admitted.
    Resume(Resume),
}

impl From<Option<reload::Restart>> for Restarted {
    fn from(cause: Option<reload::Restart>) -> Self {
        cause.map_or(Self::No, |c| Self::Undecided(c, 0))
    }
}

impl Restarted {
    /// Reads the agent's node leases if that's still undecided. A failed
    /// read stays undecided, for the next inbox look, until
    /// [`RESTART_READS`] reads have failed: then the agent waits for mail,
    /// so a read that never succeeds doesn't look forever.
    fn decide(&mut self, mail: &mut dyn LauncherMail, name: &str) -> Result<(), RunError> {
        if let Self::Undecided(cause, failed) = *self {
            let mut nodes: Vec<_> = match mail.held_nodes(name) {
                Ok(nodes) => nodes.into_iter().map(|node| node.key).collect(),
                Err(e) => {
                    let failed = failed.saturating_add(1);
                    *self = if failed >= RESTART_READS {
                        Self::No
                    } else {
                        Self::Undecided(cause, failed)
                    };
                    return Err(e);
                }
            };
            nodes.dedup();
            *self = if nodes.is_empty() {
                Self::No
            } else {
                Self::Resume(Resume {
                    why: Why::Restart(cause),
                    nodes,
                })
            };
        }
        Ok(())
    }

    /// Whether the first inbox look may start a turn without mail.
    fn waits(&self) -> bool {
        *self != Self::No
    }

    fn pending(&self) -> Option<&Resume> {
        match self {
            Self::Resume(r) => Some(r),
            _ => None,
        }
    }

    fn admitted(&mut self) {
        *self = Self::No;
    }

    /// After an admitted turn: the tasks it claimed start the next turn,
    /// replacing nothing (an admitted turn spent any resume). Whether one
    /// is queued.
    fn claimed(&mut self, tasks: &[String]) -> bool {
        if tasks.is_empty() {
            return false;
        }
        *self = Self::Resume(Resume {
            why: Why::Claimed,
            nodes: tasks.to_vec(),
        });
        true
    }
}

/// Why a turn starts with no new mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// The supervisor restarted while the agent held a node.
    Restart(reload::Restart),
    /// The agent's last turn claimed a task.
    Claimed,
}

/// A turn that goes on with its agent's work with no new mail: why, and
/// the nodes it's about (the ones the agent holds, or the tasks it
/// claimed).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resume {
    why: Why,
    nodes: Vec<String>,
}

impl Resume {
    /// The turn's cause, in its index line and lifecycle event.
    fn cause(&self) -> &'static str {
        match self.why {
            Why::Restart(_) => turn::RESUMED_AFTER_RESTART,
            Why::Claimed => turn::CLAIMED_TASK,
        }
    }

    /// The turn's instructions, before the operator's own (`--prompt`).
    fn prompt(&self, task: Option<&str>) -> String {
        let nodes = self
            .nodes
            .iter()
            .map(|n| mdkg_session::digest::clean(n))
            .collect::<Vec<_>>()
            .join(", ");
        let resumed = match self.why {
            Why::Restart(cause) => format!(
                "Your supervisor restarted ({}), and this turn resumes your work: no new mail \
                 started it. You hold {nodes}. Read that node's progress section and your last \
                 handoff, and go on from there. If you're waiting on a review or an answer, \
                 there's nothing to do: end the turn.",
                cause.describe()
            ),
            Why::Claimed => format!(
                "Your last turn claimed {nodes}, and this turn starts that work: no new mail \
                 started it. Read the node and its progress section, and go on from there. If \
                 you're waiting on a review or an answer, there's nothing to do: end the turn."
            ),
        };
        match task {
            Some(task) => format!("{resumed}\n\n{task}"),
            None => resumed,
        }
    }
}

/// The lifecycle event a turn's end makes ([`events::turn_end`]), naming
/// the turn's id, `turn_id`, when admission indexed the turn under it.
fn turn_ended(result: &Result<TurnReport, RunError>, number: u64, turn_id: Option<&str>) {
    let (kind, note) = events::turn_end_note(result, number, turn_id);
    control::note_event(kind, note);
}

/// A worker's failure, which stops the supervisor, as a lifecycle event.
fn faulted(control: &Control, name: &str, error: &RunError) {
    if let Some(supervisor) = control.supervisor() {
        supervisor.event(events::Kind::Faulted, name, None, Some(&error.code));
    }
}

/// Persist changes only; idle polling must not rewrite an unchanged record.
pub(crate) fn checkpoint(
    saved: Option<&mut progress::Locked>,
    now: Progress,
) -> Result<(), RunError> {
    if let Some(saved) = saved
        && saved.record().is_none_or(|r| r.progress != now)
    {
        saved.checkpoint(now)?;
    }
    Ok(())
}

/// One agent's turns in a row that failed with the model at capacity
/// (friction log item 21): a long resumed session can keep failing so
/// while fresh ones of the same model work. After two, the agent's next
/// turn starts a fresh session. A turn is never retried within itself for
/// capacity, so nothing it did runs twice; its mail waits for the next
/// turn, as any failed turn's does. Any other turn that ran resets the
/// count, and an idle one leaves it. Saved in the run folder after each
/// turn (`capacity/<agent>.json`), so a re-exec, a restart or a run of
/// `--once` passes keeps it.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    streak: u32,
}

pub fn capacity_path(dir: &Path, name: &str) -> PathBuf {
    dir.join("capacity")
        .join(format!("{}.json", mdkg_session::state::file_name(name)))
}

impl Capacity {
    const FRESH_AFTER: u32 = 2;

    /// The agent's saved count; none when there's no record or it can't
    /// be read, which at worst delays a fresh session.
    pub fn load(dir: &Path, name: &str) -> Self {
        fs::read(capacity_path(dir, name))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// A count that can't be saved only shifts a fresh session by a turn,
    /// so the caller warns and carries on; the error names the file.
    pub fn save(&self, dir: &Path, name: &str) -> Result<(), RunError> {
        let path = capacity_path(dir, name);
        let failed = |e: std::io::Error| {
            RunError::failure(
                mdkg_session::error::CODE_IO,
                format!("can't save the capacity count in {}: {e}", path.display()),
            )
        };
        if self.streak == 0 {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(failed(e)),
                _ => Ok(()),
            };
        }
        let tmp = path.with_extension("json.tmp");
        (|| -> std::io::Result<()> {
            fs::create_dir_all(path.parent().unwrap_or(dir))?;
            fs::write(
                &tmp,
                serde_json::to_vec(self).map_err(std::io::Error::other)?,
            )?;
            fs::rename(&tmp, &path)
        })()
        .map_err(failed)
    }

    pub fn fresh_next(&self) -> bool {
        self.streak >= Self::FRESH_AFTER
    }

    /// `fresh` says this turn was the fresh one, which starts the count
    /// again for its new session.
    pub fn after(&mut self, result: &Result<TurnReport, RunError>, fresh: bool) {
        if fresh {
            self.streak = 0;
        }
        match result {
            Err(e) if turn::at_capacity(e) => self.streak += 1,
            Ok(r) if r.outcome == Outcome::Idle => {}
            _ => self.streak = 0,
        }
    }
}

#[cfg(test)]
mod tests {
    /// A resumed turn's prompt names why its supervisor restarted, for each
    /// cause (a store move can't be re-execed into by the same build, so
    /// it's pinned here), and every node the agent holds; the operator's
    /// own instructions follow it.
    #[test]
    fn a_resumed_turns_prompt_names_its_cause_and_nodes() {
        for (cause, says) in [
            (
                reload::Restart::Definition,
                "your agent definition or its policy changed",
            ),
            (reload::Restart::Binary, "the mdkg binary was replaced"),
            (
                reload::Restart::Store,
                "a newer mdkg moved the coordinator store",
            ),
        ] {
            let resume = Resume {
                why: Why::Restart(cause),
                nodes: vec!["fix-login".into(), "fix-logout".into()],
            };
            let prompt = resume.prompt(None);
            assert!(
                prompt.starts_with(&format!("Your supervisor restarted ({says})")),
                "{prompt}"
            );
            assert!(
                prompt.contains("You hold fix-login, fix-logout."),
                "{prompt}"
            );
            assert!(prompt.contains("no new mail started it"), "{prompt}");
            let with = resume.prompt(Some("Brief."));
            assert_eq!(with, format!("{prompt}\n\nBrief."));
            assert_eq!(resume.cause(), turn::RESUMED_AFTER_RESTART);
        }
        let claimed = Resume {
            why: Why::Claimed,
            nodes: vec!["task-fix-login".into()],
        };
        let prompt = claimed.prompt(Some("Brief."));
        assert!(
            prompt.starts_with("Your last turn claimed task-fix-login, and this turn starts"),
            "{prompt}"
        );
        assert!(prompt.ends_with("\n\nBrief."), "{prompt}");
        assert_eq!(claimed.cause(), turn::CLAIMED_TASK);
    }

    /// One claim queues one turn: a second claim before it runs replaces
    /// the first (the slot holds one), an admitted turn spends it, and a
    /// turn that claimed nothing queues nothing.
    #[test]
    fn a_claim_queues_one_turn_and_no_claim_queues_none() {
        let mut slot = Restarted::No;
        assert!(!slot.claimed(&[]));
        assert_eq!(slot, Restarted::No);
        assert!(slot.claimed(&["task-a".into()]));
        assert!(slot.claimed(&["task-b".into()]));
        assert_eq!(
            slot.pending().map(|r| r.nodes.clone()),
            Some(vec!["task-b".to_string()])
        );
        slot.admitted();
        assert_eq!(slot.pending(), None);
    }

    use super::*;

    use control::{STARTUP, StopOnDrop, bounded_timeout_test, force_readiness_timeout};
    use mdkg_format::time::rfc3339_ms;

    /// The loop's own mail failures back off from 5 s to a minute,
    /// and one call that answers starts them over.
    #[test]
    fn mail_trouble_backs_off_to_a_minute_and_resets_when_mail_answers() {
        let mut b = MailBackoff::default();
        let pauses: Vec<u64> = (0..6).map(|_| b.failed().as_secs()).collect();
        assert_eq!(pauses, [5, 10, 20, 40, 60, 60]);
        b.succeeded();
        assert_eq!(b.failed(), Duration::from_secs(5));
    }

    const G: LoopGuard = LoopGuard {
        turns: 3,
        window: Duration::from_secs(60),
    };

    #[test]
    fn failures_back_off_to_five_minutes_and_reset_after_success() {
        let mut backoff = FailureBackoff::default();
        let delays: Vec<_> = (0..8).map(|_| backoff.failed().as_secs()).collect();
        assert_eq!(delays, [30, 60, 120, 240, 300, 300, 300, 300]);
        backoff.succeeded();
        assert_eq!(backoff.failed(), Duration::from_secs(30));
    }

    #[test]
    fn capacity_recovery_backs_off_only_when_the_fresh_turn_also_fails() {
        let at_capacity = Err(RunError::failure(
            mdkg_session::error::CODE_AGENT_FAILED,
            "the agent exited with exit status: 1",
        )
        .and_hint(turn::CAPACITY_HINT));
        let mut capacity = Capacity::default();
        let mut failures = FailureBackoff::default();
        for expected in [30, 60, 120, 240, 300, 300] {
            // Two resumed failures request a fresh session. After a failed fresh
            // session, one further resumed failure reaches that threshold again.
            while !capacity.fresh_next() {
                assert_eq!(failures.after_turn(&at_capacity, false), None);
                capacity.after(&at_capacity, false);
            }
            assert_eq!(
                failures.after_turn(&at_capacity, true),
                Some(Duration::from_secs(expected))
            );
            capacity.after(&at_capacity, true);
        }
        // Errors without the capacity diagnosis never take the recovery exemption,
        // including when resuming rather than starting a fresh session.
        for code in [
            mdkg_session::error::CODE_LOGIN_REQUIRED,
            mdkg_session::error::CODE_AGENT_FAILED,
        ] {
            failures.succeeded();
            assert_eq!(
                failures.after_turn(&Err(RunError::failure(code, "failed")), false),
                Some(Duration::from_secs(30))
            );
        }
    }

    #[test]
    fn a_thread_pauses_at_the_limit_and_runs_again_as_turns_leave_the_window() {
        let mut g = Guard::default();
        for t in [0, 10_000, 20_000] {
            assert!(g.paused(&G, t).is_empty());
            g.record(&G, "c room:r", t);
        }
        assert_eq!(g.paused(&G, 20_000), ["c room:r"]);
        assert_eq!(g.next_cooldown(&G, 20_000), Some(Duration::from_secs(40)));
        // Another thread isn't paused.
        g.record(&G, "d from:x", 20_000);
        assert_eq!(g.paused(&G, 20_000), ["c room:r"]);
        // The first turn leaves the window at 60 s.
        assert!(g.paused(&G, 60_000).is_empty());
        assert_eq!(g.next_cooldown(&G, 60_000), None);
    }

    #[test]
    fn a_person_clears_a_thread_and_the_record_round_trips() {
        let dir = std::env::temp_dir().join(format!("mdkg-guard-{}", uuid::Uuid::now_v7()));
        Guard::update(&dir, "codex:pr1", false, |g| {
            for t in [0, 1, 2] {
                g.record(&G, "c room:r", t);
            }
            Ok(())
        })
        .expect("charge");
        assert!(guard_path(&dir, "codex:pr1").ends_with("guard/codex%3Apr1.json"));
        let back = Guard::read(&dir, "codex:pr1").expect("read");
        assert_eq!(back.paused(&G, 3), ["c room:r"]);
        Guard::update(&dir, "codex:pr1", false, |g| {
            g.clear(Some("c room:r"));
            Ok(())
        })
        .expect("clear");
        assert!(
            Guard::read(&dir, "codex:pr1")
                .expect("read")
                .paused(&G, 3)
                .is_empty()
        );
        // A record that can't be read refuses a charge, and only a person's
        // start-over replaces it.
        fs::write(guard_path(&dir, "codex:pr1"), "{").expect("w");
        assert!(Guard::read(&dir, "codex:pr1").is_err());
        assert!(Guard::update(&dir, "codex:pr1", false, |_| Ok(())).is_err());
        Guard::update(&dir, "codex:pr1", true, |g| {
            g.clear(None);
            Ok(())
        })
        .expect("start over");
        assert!(Guard::read(&dir, "codex:pr1").is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_updates_lose_no_charge() {
        let dir = std::env::temp_dir().join(format!("mdkg-guard-{}", uuid::Uuid::now_v7()));
        let wide = LoopGuard {
            turns: 1000,
            window: Duration::from_secs(3600),
        };
        std::thread::scope(|s| {
            for t in 0..8 {
                let dir = &dir;
                s.spawn(move || {
                    for _ in 0..25 {
                        Guard::update(dir, "a", false, |g| {
                            g.record(&wide, &format!("t{t}"), mdkg_format::time::now_ms());
                            Ok(())
                        })
                        .expect("charge");
                    }
                });
            }
        });
        let g = Guard::read(&dir, "a").expect("read");
        assert_eq!(g.threads.values().map(Vec::len).sum::<usize>(), 200);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn two_capacity_failures_in_a_row_make_the_next_turn_fresh() {
        use mdkg_session::error::CODE_AGENT_FAILED;
        let at_capacity = || {
            Err(
                RunError::failure(CODE_AGENT_FAILED, "the agent exited with exit status: 1")
                    .and_hint(turn::CAPACITY_HINT)
                    .and_hint("the turn's files are in /tmp/t"),
            )
        };
        let other = || {
            Err(RunError::failure(
                CODE_AGENT_FAILED,
                "the agent exited with exit status: 1",
            ))
        };
        let mut c = Capacity::default();
        c.after(&at_capacity(), false);
        assert!(!c.fresh_next(), "one isn't enough");
        // Any other failure breaks the run.
        c.after(&other(), false);
        c.after(&at_capacity(), false);
        assert!(!c.fresh_next());
        c.after(&at_capacity(), false);
        assert!(c.fresh_next(), "two in a row");
        // The fresh turn starts the count again for its new session, whether
        // it then runs or is at capacity too.
        c.after(&at_capacity(), true);
        assert!(!c.fresh_next());
        c.after(&at_capacity(), false);
        assert!(c.fresh_next());
        c.after(&other(), true);
        assert!(!c.fresh_next());
    }

    #[test]
    fn the_capacity_count_survives_a_restart() {
        use mdkg_session::error::CODE_AGENT_FAILED;
        let dir = std::env::temp_dir().join(format!("mdkg-capacity-{}", uuid::Uuid::now_v7()));
        let failed = Err(RunError::failure(
            CODE_AGENT_FAILED,
            "the agent exited with exit status: 1",
        )
        .and_hint(turn::CAPACITY_HINT));
        let mut c = Capacity::load(&dir, "codex:pr19");
        c.after(&failed, false);
        c.save(&dir, "codex:pr19").expect("save");
        // A new process reads it back.
        let mut c = Capacity::load(&dir, "codex:pr19");
        assert!(!c.fresh_next());
        c.after(&failed, false);
        c.save(&dir, "codex:pr19").expect("save");
        assert!(Capacity::load(&dir, "codex:pr19").fresh_next());
        // Reset clears the file.
        let mut c = Capacity::load(&dir, "codex:pr19");
        c.after(&failed, true);
        c.after(&Err(RunError::failure(CODE_AGENT_FAILED, "other")), false);
        c.save(&dir, "codex:pr19").expect("save");
        assert!(!capacity_path(&dir, "codex:pr19").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_capacity_count_that_cant_be_saved_names_its_file() {
        let dir = std::env::temp_dir().join(format!("mdkg-capacity-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&dir).unwrap();
        // A file where the folder belongs: neither a save nor a reset works.
        fs::write(dir.join("capacity"), "").unwrap();
        let mut c = Capacity::default();
        c.after(
            &Err(
                RunError::failure(mdkg_session::error::CODE_AGENT_FAILED, "x")
                    .and_hint(turn::CAPACITY_HINT),
            ),
            false,
        );
        let e = c.save(&dir, "a").expect_err("can't save");
        assert!(e.message.contains("capacity/a.json"), "{}", e.message);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_cap_is_the_smallest_set_concurrency() {
        let mk = |c: Option<usize>| Supervised {
            name: "a".into(),
            policy: Policy {
                concurrency: c,
                ..Policy::default()
            },
            opts: TurnOptions::default(),
        };
        assert_eq!(cap(&[mk(None), mk(None)]), None);
        assert_eq!(cap(&[mk(Some(3)), mk(None), mk(Some(2))]), Some(2));
    }

    #[derive(Debug)]
    struct BlockedRead {
        entered: std::sync::mpsc::Sender<()>,
        released: std::sync::Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    #[derive(Debug)]
    struct IdleMail {
        control: Control,
        waited: std::sync::mpsc::Sender<(Option<u64>, u64)>,
        blocked_read: Option<BlockedRead>,
        live_mail: bool,
        claims: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        stop_on_wait: bool,
        claim_error: &'static str,
    }

    impl Mail for IdleMail {
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            if let Some(blocked) = self.blocked_read.take() {
                let _ = blocked.entered.send(());
                // Dropping the scope's only sender cancels this read on
                // success or unwind; there is no second barrier party to lose.
                let _ = blocked.released.lock().expect("read gate").recv();
            }
            if self.live_mail {
                Ok(mdkg_session::mail::Inbox {
                    lease_requests: Vec::new(),
                    messages: vec![mdkg_session::mail::Message {
                        message_id: "sample-message".into(),
                        seq: 1,
                        context_id: None,
                        kind: "handoff".into(),
                        sender: "sender".into(),
                        via: None,
                        room: None,
                        sent_at: None,
                        digest: String::new(),
                        nodes: Vec::new(),
                        supersedes: Vec::new(),
                        parts: vec![],
                    }],
                    cursor: Some(1),
                    more: false,
                })
            } else {
                Ok(mdkg_session::mail::Inbox::default())
            }
        }
        fn wait(
            &mut self,
            _: &str,
            after: Option<u64>,
            seconds: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            self.waited
                .send((after, seconds))
                .expect("wait observation");
            if self.stop_on_wait {
                self.control.request_stop();
            } else {
                pause(Duration::from_secs(600));
            }
            Ok(None)
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("unexpected import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("unexpected ack")
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            self.claims
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // A lease held elsewhere loops again without a turn; stopping
            // here ends that loop at its top.
            if self.claim_error == "coord.lease_held" {
                self.control.request_stop();
            }
            Err(RunError::failure(self.claim_error, "unexpected turn"))
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            panic!("unexpected release")
        }
        fn holder(&self) -> String {
            "test".into()
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("unexpected reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("unexpected holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("unexpected note")
        }
    }
    impl LauncherMail for IdleMail {}

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn saved_idle_agent() -> (Scratch, Supervised, Up) {
        let path = std::env::temp_dir().join(format!("mdkg-control-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&path).expect("scratch");
        let (agent, how) = saved_idle_agent_at(&path);
        (Scratch(path), agent, how)
    }

    /// The idle agent of [`saved_idle_agent`], saved in run dir `path`.
    fn saved_idle_agent_at(path: &Path) -> (Supervised, Up) {
        let saved = state::resolve(
            "worker",
            None,
            state::SpecFlags {
                harness: Some(mdkg_session::Harness::Claude),
                role: Some(mdkg_session::Role::Reviewer),
                ..Default::default()
            },
            path,
        )
        .expect("spec");
        state::save(path, &saved).expect("save");
        (
            Supervised {
                name: "worker".into(),
                policy: Policy::default(),
                opts: TurnOptions::default(),
            },
            Up {
                wait_secs: 600,
                max_turns: Some(3),
                once: false,
                pause: Duration::from_secs(600),
                fresh: true,
            },
        )
    }

    /// A mailbox whose every wait starts children and returns at once, as
    /// the loop in the 2026-11-08 fork storm did. It requests a stop after
    /// `cap` waits, so a guard that never trips fails the test instead of
    /// hanging it.
    struct SpawningMail {
        control: Control,
        waits: usize,
        cap: usize,
    }

    impl Mail for SpawningMail {
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            Ok(mdkg_session::mail::Inbox::default())
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            self.waits += 1;
            if self.waits >= self.cap {
                self.control.request_stop();
                return Ok(None);
            }
            for _ in 0..3 {
                let child = mdkg_git::children::spawn(
                    std::process::Command::new("/usr/bin/true")
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null()),
                )
                .expect("true starts");
                child.child().wait().expect("true ends");
            }
            Ok(None)
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("unexpected import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("unexpected ack")
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            panic!("unexpected claim")
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            panic!("unexpected release")
        }
        fn holder(&self) -> String {
            "test".into()
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("unexpected reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("unexpected holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("unexpected note")
        }
    }
    impl LauncherMail for SpawningMail {}

    /// A mailbox whose waits fail while the store is busy (`true` in
    /// `fails`, one per wait, in order) and answer with no mail once it's
    /// free. It requests a stop at the end of the script and records when
    /// each wait started.
    struct BusyMail {
        control: Control,
        fails: Vec<bool>,
        at: std::sync::Arc<Mutex<Vec<std::time::Instant>>>,
    }

    impl Mail for BusyMail {
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            Ok(mdkg_session::mail::Inbox::default())
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            let mut at = self.at.lock().expect("times");
            at.push(std::time::Instant::now());
            let n = at.len();
            drop(at);
            if n >= self.fails.len() {
                self.control.request_stop();
            }
            if self.fails.get(n - 1).copied().unwrap_or(false) {
                Err(RunError::failure(
                    mdkg_session::error::CODE_MAIL_FAILED,
                    "store busy (stand-in)",
                ))
            } else {
                Ok(None)
            }
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("unexpected import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("unexpected ack")
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            panic!("unexpected claim")
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            panic!("unexpected release")
        }
        fn holder(&self) -> String {
            "test".into()
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("unexpected reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("unexpected holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("unexpected note")
        }
    }
    impl LauncherMail for BusyMail {}

    /// The supervisor's recovery from a busy store, through its own loop:
    /// two failed waits pause 5 s then 10 s (never the turn backoff's
    /// 30 s), the first wait after the store is free answers, and a later
    /// failure starts the backoff over at 5 s.
    #[test]
    fn a_supervisor_whose_waits_fail_while_the_store_is_busy_recovers_when_it_is_free() {
        let (dir, agent, mut how) = saved_idle_agent();
        how.max_turns = None;
        how.pause = Duration::from_secs(5);
        let control = Control::default();
        let at = std::sync::Arc::new(Mutex::new(Vec::new()));
        let troubles = std::sync::atomic::AtomicUsize::new(0);
        up_controlled(
            &|_| BusyMail {
                control: control.clone(),
                fails: vec![true, true, false, true, false],
                at: at.clone(),
            },
            &dir.0,
            &[agent],
            &how,
            &|_, e| {
                if matches!(e, Event::Trouble(_)) {
                    troubles.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            },
            &control,
        )
        .expect("the supervisor stops cleanly");
        let at = at.lock().expect("times");
        assert_eq!(at.len(), 5, "every wait ran");
        let gaps: Vec<f64> = at.windows(2).map(|w| (w[1] - w[0]).as_secs_f64()).collect();
        let near = |gap: f64, want: f64| gap >= want - 0.5 && gap < want + 4.0;
        assert!(near(gaps[0], 5.0), "first failure pauses 5 s: {gaps:?}");
        assert!(near(gaps[1], 10.0), "second pauses 10 s: {gaps:?}");
        assert!(gaps[2] < 4.0, "an answered wait doesn't pause: {gaps:?}");
        assert!(near(gaps[3], 5.0), "the backoff started over: {gaps:?}");
        assert_eq!(troubles.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    /// R1 of the spawn guard: a loop that spawns without end stops the
    /// supervisor with the guard's code, within a few seconds, instead of
    /// looping on.
    #[test]
    fn a_supervisor_loop_that_spawns_without_end_stops_itself() {
        let (dir, agent, mut how) = saved_idle_agent();
        how.max_turns = None;
        let control = Control::default();
        let started = std::time::Instant::now();
        let result = up_controlled(
            &|_| SpawningMail {
                control: control.clone(),
                waits: 0,
                cap: 20_000,
            },
            &dir.0,
            &[agent],
            &how,
            &|_, _| {},
            &control,
        );
        let error = result.expect_err("the guard stops the supervisor");
        assert_eq!(
            error.code,
            crate::spawn_guard::CODE_SPAWN_GUARD,
            "{error:?}"
        );
        assert!(error.message.contains("spawn guard"), "{}", error.message);
        assert!(
            error
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("don't restart")),
            "{error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn wake_kinds_leave_excluded_headless_mail_unacked_and_available() {
        let control = Control::default();
        let (waited, _) = std::sync::mpsc::channel();
        let mut mail = IdleMail {
            control,
            waited,
            blocked_read: None,
            live_mail: true,
            claims: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stop_on_wait: false,
            claim_error: mdkg_session::error::CODE_AGENT_FAILED,
        };
        let questions = vec!["question".into()];
        let deferred = turn::peek_for(&mut mail, "worker", &[], false, Some(&questions)).unwrap();
        assert!(!deferred.live);
        assert_eq!(deferred.cursor, Some(1));
        assert!(
            !turn::peek_for(&mut mail, "worker", &[], false, Some(&[]))
                .unwrap()
                .live
        );
        assert!(
            turn::peek_for(&mut mail, "worker", &[], false, None)
                .unwrap()
                .live
        );
        let handoffs = vec!["handoff".into()];
        assert!(
            turn::peek_for(&mut mail, "worker", &[], false, Some(&handoffs))
                .unwrap()
                .live
        );
        assert_eq!(mail.inbox("worker", 10).unwrap().messages.len(), 1);
    }

    #[test]
    fn durable_unclaimed_once_returns_without_spinning_or_charging() {
        bounded_test(
            "supervise::tests::durable_unclaimed_once_returns_without_spinning_or_charging",
            || {
                let (scratch, agent, mut how) = saved_idle_agent();
                let dir = scratch.0.join(".git/mdkg/run");
                fs::create_dir_all(&dir).unwrap();
                let state = mdkg_session::state::load(&scratch.0, "worker")
                    .unwrap()
                    .unwrap();
                state::save(&dir, &state).unwrap();
                let mut saved =
                    progress::Locked::open(&dir, uuid::Uuid::now_v7(), "worker").unwrap();
                saved.start(&"a".repeat(64), None).unwrap();
                let before = saved.record().unwrap().clone();
                let control = Control::default();
                let (waited, _) = std::sync::mpsc::channel();
                let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let make = |_: &str| IdleMail {
                    control: control.clone(),
                    waited: waited.clone(),
                    blocked_read: None,
                    live_mail: true,
                    claims: claims.clone(),
                    stop_on_wait: false,
                    claim_error: mdkg_session::error::CODE_AGENT_FAILED,
                };
                how.once = true;
                let counts = up_durable(
                    &make,
                    &dir,
                    &[agent],
                    &how,
                    &|_, _| (),
                    &control,
                    std::slice::from_mut(&mut saved),
                )
                .unwrap();
                assert_eq!(counts, [0]);
                assert_eq!(claims.load(std::sync::atomic::Ordering::Relaxed), 1);
                assert_eq!(saved.record().unwrap(), &before);
            },
        );
    }

    /// Live mail on every look; every turn fails at its claim; its waits
    /// fail and succeed in turn, and the tenth asks the supervisor to stop.
    struct FlakyMail {
        control: Control,
        waits: usize,
    }

    impl Mail for FlakyMail {
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            Ok(mdkg_session::mail::Inbox {
                lease_requests: Vec::new(),
                messages: vec![mdkg_session::mail::Message {
                    message_id: "sample-message".into(),
                    seq: 1,
                    context_id: None,
                    kind: "handoff".into(),
                    sender: "sender".into(),
                    via: None,
                    room: None,
                    sent_at: None,
                    digest: String::new(),
                    nodes: Vec::new(),
                    supersedes: Vec::new(),
                    parts: vec![],
                }],
                cursor: Some(1),
                more: false,
            })
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            self.waits += 1;
            if self.waits >= 10 {
                self.control.request_stop();
                return Ok(None);
            }
            if self.waits % 2 == 1 {
                return Err(RunError::failure(
                    mdkg_session::error::CODE_MAIL_FAILED,
                    "a transient read error",
                ));
            }
            Ok(Some(mdkg_session::mail::Inbox::default()))
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("unexpected import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("unexpected ack")
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            Err(RunError::failure(
                mdkg_session::error::CODE_AGENT_FAILED,
                "a failed turn",
            ))
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            panic!("unexpected release")
        }
        fn holder(&self) -> String {
            "test".into()
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("unexpected reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("unexpected holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("unexpected note")
        }
    }
    impl LauncherMail for FlakyMail {}

    /// No mail, ever. The agent's node-lease reads fail `failing_reads`
    /// times, then name one node; every turn fails at its claim, and the
    /// `stop_at`th claim, or any wait, asks the supervisor to stop.
    struct RestartMail {
        control: Control,
        failing_reads: usize,
        reads: usize,
        claims: usize,
        stop_at: usize,
        waits: usize,
    }

    impl Mail for RestartMail {
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            Ok(mdkg_session::mail::Inbox::default())
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            self.waits += 1;
            self.control.request_stop();
            Ok(None)
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("unexpected import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("unexpected ack")
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            self.claims += 1;
            if self.claims >= self.stop_at {
                self.control.request_stop();
            }
            Err(RunError::failure(
                "coord.lease_held",
                "a person's run holds the turn",
            ))
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            panic!("unexpected release")
        }
        fn holder(&self) -> String {
            "test".into()
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("unexpected reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("unexpected holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("unexpected note")
        }
    }
    impl LauncherMail for RestartMail {
        fn held_nodes(&mut self, _: &str) -> Result<Vec<mdkg_session::mail::HeldNode>, RunError> {
            self.reads += 1;
            if self.reads <= self.failing_reads {
                return Err(RunError::failure(
                    mdkg_session::error::CODE_MAIL_FAILED,
                    "a transient read error",
                ));
            }
            Ok(vec![mdkg_session::mail::HeldNode {
                key: "task-1".into(),
                scope: String::new(),
            }])
        }
    }

    /// A restarted supervisor's resume outlives what fails before its turn
    /// is admitted: a failed node-lease read is read again at the next
    /// inbox look, on the mail backoff, and a turn whose claim is refused
    /// (a person's `run` holds it) is tried again after the turn backoff.
    /// Neither falls back to waiting for mail, unless the lease read fails
    /// [`RESTART_READS`] times.
    #[test]
    fn a_restarts_resume_survives_a_failed_lease_read_and_a_refused_claim() {
        // (failing reads, claim that stops it, reads, claims, waits, pauses
        // in s). Reads that keep failing give up after RESTART_READS, and
        // the agent waits for mail.
        for (failing_reads, stop_at, reads, claims, waits, secs) in [
            (0, 2, 1, 2, 0, vec![30, 60]),
            (3, 1, 4, 1, 0, vec![5, 10, 30]),
            (usize::MAX, 1, 5, 0, 1, vec![5, 10, 20, 40]),
        ] {
            let (scratch, agent, mut how) = saved_idle_agent();
            how.pause = Duration::ZERO;
            how.max_turns = None;
            let dir = scratch.0.join(".git/mdkg/run");
            fs::create_dir_all(&dir).unwrap();
            let state = mdkg_session::state::load(&scratch.0, "worker")
                .unwrap()
                .unwrap();
            state::save(&dir, &state).unwrap();
            let mut saved = progress::Locked::open(&dir, uuid::Uuid::now_v7(), "worker").unwrap();
            saved.start(&"a".repeat(64), None).unwrap();
            saved.mark_restarted(reload::Restart::Binary);
            let control = Control::default();
            let mut mail = RestartMail {
                control: control.clone(),
                failing_reads,
                reads: 0,
                claims: 0,
                stop_at,
                waits: 0,
            };
            let (ran, pauses) = control::recording_pauses(|| {
                control::with_control(Some(&control), || {
                    control::with_agent(&agent.name, || {
                        supervise(
                            &mut mail,
                            &dir,
                            &agent,
                            &how,
                            None,
                            &|_, _| (),
                            Some(&mut saved),
                        )
                    })
                })
            });
            assert_eq!(ran.expect("stopped"), 0, "{failing_reads}");
            assert_eq!(
                (mail.reads, mail.claims, mail.waits),
                (reads, claims, waits),
                "{failing_reads}"
            );
            let got: Vec<u64> = pauses.iter().map(Duration::as_secs).collect();
            assert_eq!(got, secs, "{failing_reads}");
        }
    }

    #[test]
    fn mail_errors_and_failed_turns_back_off_on_streaks_of_their_own() {
        let (dir, agent, mut how) = saved_idle_agent();
        how.pause = Duration::ZERO;
        how.max_turns = None;
        let control = Control::default();
        let mut mail = FlakyMail {
            control: control.clone(),
            waits: 0,
        };
        let (ran, pauses) = control::recording_pauses(|| {
            control::with_control(Some(&control), || {
                control::with_agent(&agent.name, || {
                    supervise(&mut mail, &dir.0, &agent, &how, None, &|_, _| (), None)
                })
            })
        });
        assert_eq!(ran.expect("stopped"), 5, "five failed turns ran");
        let secs: Vec<u64> = pauses.iter().map(Duration::as_secs).collect();
        // Turns' delays grow to 300 s though a good look comes between each
        // two; each mail error, after a good look, stays at the mail
        // backoff's first delay (5 s).
        assert_eq!(secs, [30, 5, 60, 5, 120, 5, 240, 5, 300, 5], "{secs:?}");
    }

    #[test]
    fn a_failed_turn_backs_off_despite_live_mail_and_stop_wakes_it() {
        for code in [
            mdkg_session::error::CODE_LOGIN_REQUIRED,
            mdkg_session::error::CODE_AGENT_FAILED,
        ] {
            let (dir, agent, mut how) = saved_idle_agent();
            how.pause = Duration::ZERO;
            let control = Control::default();
            let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (waited, _) = std::sync::mpsc::channel();
            let make = |_: &str| IdleMail {
                control: control.clone(),
                waited: waited.clone(),
                blocked_read: None,
                live_mail: true,
                claims: claims.clone(),
                stop_on_wait: false,
                claim_error: code,
            };
            let (failed, failure) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                struct StopOnDrop(Control);
                impl Drop for StopOnDrop {
                    fn drop(&mut self) {
                        self.0.request_stop();
                    }
                }
                let _stop = StopOnDrop(control.clone());
                let worker = scope.spawn(|| {
                    up_controlled(
                        &make,
                        &dir.0,
                        &[agent],
                        &how,
                        &|_, event| {
                            if matches!(event, Event::Turn(Err(_))) {
                                failed.send(()).unwrap();
                            }
                        },
                        &control,
                    )
                });
                failure.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(failure.recv_timeout(Duration::from_millis(200)).is_err());
                assert_eq!(claims.load(std::sync::atomic::Ordering::Relaxed), 1);
                let stopped = std::time::Instant::now();
                control.request_stop();
                worker.join().unwrap().unwrap();
                assert!(stopped.elapsed() < Duration::from_secs(1));
            });
        }
    }

    #[test]
    fn controlled_wait_preserves_retry_cursor_and_remaining_turn_budget() {
        let (dir, agent, mut how) = saved_idle_agent();
        let progress = Progress {
            ran: 2,
            seen: Some(17),
            check_inbox: false,
        };
        let control = Control::from_progress(BTreeMap::from([("worker".into(), progress)]));
        let (waited, observations) = std::sync::mpsc::channel();
        let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make = |_: &str| IdleMail {
            control: control.clone(),
            waited: waited.clone(),
            blocked_read: None,
            live_mail: false,
            claims: claims.clone(),
            stop_on_wait: true,
            claim_error: mdkg_session::error::CODE_AGENT_FAILED,
        };
        let ran = up_controlled(
            &make,
            &dir.0,
            std::slice::from_ref(&agent),
            &how,
            &|_, _| (),
            &control,
        )
        .expect("up");
        assert_eq!(ran, [2]);
        assert_eq!(observations.try_recv().expect("wait"), (Some(17), 600));
        assert_eq!(control.progress()["worker"], progress);
        // At the original cap, the replacement process does not reset its
        // budget or inspect the inbox, even if --fresh is still in argv.
        let resumed = Control::from_progress(control.progress());
        how.max_turns = Some(2);
        let make_resumed = |_: &str| IdleMail {
            control: resumed.clone(),
            waited: waited.clone(),
            blocked_read: None,
            live_mail: false,
            claims: claims.clone(),
            stop_on_wait: true,
            claim_error: mdkg_session::error::CODE_AGENT_FAILED,
        };
        assert_eq!(
            up_controlled(&make_resumed, &dir.0, &[agent], &how, &|_, _| (), &resumed)
                .expect("capped"),
            [2]
        );
        assert!(observations.try_recv().is_err());
        assert_eq!(claims.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// A supervisor that starts with a kept retry waits for its time
    /// instead of running the failed turn's mail at once: a usage limit's
    /// retry still waits for the reset after a restart.
    #[test]
    fn a_restarted_supervisor_waits_for_its_kept_retry() {
        let top = std::env::temp_dir().join(format!("mdkg-retry-up-{}", uuid::Uuid::now_v7()));
        let run = top.join(".git/mdkg/run");
        fs::create_dir_all(&run).expect("run dir");
        let _scratch = Scratch(top);
        let run = run.canonicalize().expect("run dir");
        let (agent, how) = saved_idle_agent_at(&run);
        let now = mdkg_format::time::now_ms();
        let mut kept = retry::Retry::default();
        kept.failed(
            &crate::policy::Backoff::default(),
            mdkg_session::cause::Cause::Cap,
            now,
            Some(now + 5_000),
        );
        retry::store(&run, "worker", &kept);
        assert_eq!(retry::load(&run, "worker"), kept, "kept");
        let progress = Progress {
            ran: 0,
            seen: Some(3),
            check_inbox: false,
        };
        let control = Control::from_progress(BTreeMap::from([("worker".into(), progress)]));
        let (waited, observations) = std::sync::mpsc::channel();
        let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make = |_: &str| IdleMail {
            control: control.clone(),
            waited: waited.clone(),
            blocked_read: None,
            live_mail: true,
            claims: claims.clone(),
            stop_on_wait: true,
            claim_error: mdkg_session::error::CODE_AGENT_FAILED,
        };
        up_controlled(&make, &run, &[agent], &how, &|_, _| (), &control).expect("up");
        assert_eq!(
            claims.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the mail waits for the retry's time"
        );
        let (_, seconds) = observations.try_recv().expect("wait");
        assert!((4..=6).contains(&seconds), "waited {seconds} s");
        assert_eq!(retry::load(&run, "worker"), kept, "still kept");
    }

    /// A due narrowed retry whose turn never starts (its lease is held
    /// elsewhere) stays pending with its cause, so the turn that does run
    /// still gets the narrowing note, and only that turn counts as the
    /// narrowed retry.
    #[test]
    fn a_retry_whose_turn_never_starts_stays_pending() {
        let top = std::env::temp_dir().join(format!("mdkg-retry-held-{}", uuid::Uuid::now_v7()));
        let run = top.join(".git/mdkg/run");
        fs::create_dir_all(&run).expect("run dir");
        let _scratch = Scratch(top);
        let run = run.canonicalize().expect("run dir");
        let (mut agent, how) = saved_idle_agent_at(&run);
        let schedule = crate::policy::Backoff::default();
        agent.policy.retry = crate::policy::Retry::Backoff(schedule.clone());
        let mut kept = retry::Retry::default();
        // Failed an hour ago, so the narrowed retry is due now.
        let plan = kept.failed(
            &schedule,
            mdkg_session::cause::Cause::Context,
            mdkg_format::time::now_ms() - 3_600_000,
            None,
        );
        assert!(matches!(plan, retry::Plan::At { narrow: true, .. }));
        retry::store(&run, "worker", &kept);
        let control = Control::default();
        let (waited, _) = std::sync::mpsc::channel();
        let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make = |_: &str| IdleMail {
            control: control.clone(),
            waited: waited.clone(),
            blocked_read: None,
            live_mail: true,
            claims: claims.clone(),
            stop_on_wait: true,
            claim_error: "coord.lease_held",
        };
        up_controlled(&make, &run, &[agent], &how, &|_, _| (), &control).expect("up");
        assert_eq!(
            claims.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the retry's turn tried to start"
        );
        let after = retry::load(&run, "worker");
        assert_eq!(after, kept, "the retry is still pending, narrowed");
        assert_eq!(after.cause(), Some(mdkg_session::cause::Cause::Context));
    }

    /// A worker whose loop guard cools down in 5 s waits 5 s, not the
    /// 30 s floor, so the paused thread resumes at its deadline.
    #[test]
    fn a_worker_cooldown_cuts_the_idle_floor_short() {
        let (dir, mut agent, how) = saved_idle_agent();
        let guard = crate::policy::LoopGuard {
            turns: 1,
            window: Duration::from_secs(60),
        };
        agent.policy.loop_guard = Some(guard);
        Guard::update(&dir.0, "worker", false, |g| {
            g.record(&guard, "thread", mdkg_format::time::now_ms() - 55_000);
            Ok(())
        })
        .expect("guard");
        let progress = Progress {
            ran: 0,
            seen: Some(3),
            check_inbox: false,
        };
        let control = Control::from_progress(BTreeMap::from([("worker".into(), progress)]));
        let (waited, observations) = std::sync::mpsc::channel();
        let make = |_: &str| IdleMail {
            control: control.clone(),
            waited: waited.clone(),
            blocked_read: None,
            live_mail: false,
            claims: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stop_on_wait: true,
            claim_error: mdkg_session::error::CODE_AGENT_FAILED,
        };
        up_controlled(&make, &dir.0, &[agent], &how, &|_, _| (), &control).expect("up");
        let (_, seconds) = observations.try_recv().expect("wait");
        assert!((5..=6).contains(&seconds), "waited {seconds} s");
    }

    #[test]
    fn an_idle_wait_keeps_its_floor_unless_a_cooldown_ends_sooner() {
        let control = Control::default();
        with_control(Some(&control), || {
            assert_eq!(idle_wait_secs(5, None), 30, "the floor");
            assert_eq!(idle_wait_secs(600, None), 600);
            assert_eq!(idle_wait_secs(600, Some(Duration::from_millis(4_200))), 5);
            assert_eq!(idle_wait_secs(600, Some(Duration::ZERO)), 1);
            assert_eq!(idle_wait_secs(5, Some(Duration::from_secs(90))), 30);
        });
        assert_eq!(idle_wait_secs(5, None), 5, "no floor outside a supervisor");
    }

    #[test]
    fn a_stop_request_drains_one_agent_and_frees_its_progress_while_a_sibling_runs() {
        bounded_test(
            "supervise::tests::a_stop_request_drains_one_agent_and_frees_its_progress_while_a_sibling_runs",
            || {
                let (scratch, worker, how) = saved_idle_agent();
                let dir = scratch.0.join(".git/mdkg/run");
                fs::create_dir_all(&dir).unwrap();
                let graph = uuid::Uuid::now_v7();
                let mut other = worker.clone();
                other.name = "other".into();
                let mut saved = Vec::new();
                for name in ["other", "worker"] {
                    let mut state =
                        mdkg_session::state::load::<state::AgentState>(&scratch.0, "worker")
                            .unwrap()
                            .unwrap();
                    state.spec.name = name.into();
                    state::save(&dir, &state).unwrap();
                    let mut locked = progress::Locked::open(&dir, graph, name).unwrap();
                    locked.start(&"a".repeat(64), None).unwrap();
                    saved.push(locked);
                }
                let names = ["other".to_string(), "worker".to_string()];
                let supervisor = std::sync::Arc::new(
                    registry::Registered::register(&dir, &names, None, None)
                        .unwrap()
                        .unwrap(),
                );
                let control = Control::default();
                control.set_supervisor(supervisor.clone());
                let (waited, observations) = std::sync::mpsc::channel();
                let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let make = |_: &str| IdleMail {
                    control: control.clone(),
                    waited: waited.clone(),
                    blocked_read: None,
                    live_mail: false,
                    claims: claims.clone(),
                    stop_on_wait: false,
                    claim_error: mdkg_session::error::CODE_AGENT_FAILED,
                };
                let (events, stopped) = std::sync::mpsc::channel::<String>();
                let events = Mutex::new(events);
                let on = |name: &str, event: Event<'_>| {
                    if matches!(event, Event::Stopped) {
                        let _ = events.lock().unwrap().send(name.to_string());
                    }
                };
                let agents = [other, worker];
                std::thread::scope(|s| {
                    let _stop = StopOnDrop(control.clone());
                    let run = s.spawn(|| {
                        up_durable(&make, &dir, &agents, &how, &on, &control, &mut saved)
                    });
                    // Both idle in their mail waits.
                    for _ in 0..2 {
                        observations.recv_timeout(STARTUP).expect("idle wait");
                    }
                    let request = stop::Request::drain(
                        "peer",
                        rfc3339_ms(mdkg_format::time::now_ms()),
                        &supervisor.id(),
                    );
                    stop::write(&dir, "worker", &request).unwrap();
                    // Within a poll, not at the end of its wait.
                    assert_eq!(
                        stopped.recv_timeout(Duration::from_secs(5)).unwrap(),
                        "worker"
                    );
                    assert_eq!(stop::read(&dir, "worker").unwrap(), None);
                    let (found, _) = registry::list(&dir).unwrap();
                    assert_eq!(
                        registry::running(&found, "worker").unwrap().1,
                        registry::AgentState::Stopped
                    );
                    assert_eq!(
                        registry::running(&found, "other").unwrap().1,
                        registry::AgentState::Idle
                    );
                    // The drained agent's watch is finished and free; its
                    // sibling's is still held.
                    let mut again = progress::Locked::open(&dir, graph, "worker").unwrap();
                    assert!(again.record().unwrap().finished);
                    again.start(&"a".repeat(64), None).unwrap();
                    drop(again);
                    assert!(progress::Locked::open(&dir, graph, "other").is_err());
                    assert!(!run.is_finished());
                    control.request_stop();
                    assert_eq!(run.join().unwrap().unwrap(), [0, 0]);
                });
                assert!(saved[1].released());
                assert!(!saved[0].released());
                assert_eq!(claims.load(std::sync::atomic::Ordering::Relaxed), 0);
            },
        );
    }

    #[test]
    fn a_stop_request_for_another_supervisor_is_not_this_ones() {
        let (scratch, worker, _) = saved_idle_agent();
        let dir = scratch.0.join(".git/mdkg/run");
        fs::create_dir_all(&dir).unwrap();
        let supervisor = std::sync::Arc::new(
            registry::Registered::register(&dir, &["worker".into()], None, None)
                .unwrap()
                .unwrap(),
        );
        let control = Control::default();
        control.set_supervisor(supervisor.clone());
        let request =
            stop::Request::drain("peer", rfc3339_ms(0), &uuid::Uuid::now_v7().to_string());
        stop::write(&dir, &worker.name, &request).unwrap();
        control::with_control(Some(&control), || {
            control::with_agent(&worker.name, || {
                assert!(!stop_requested());
                stop::write(
                    &dir,
                    &worker.name,
                    &stop::Request::drain("peer", rfc3339_ms(0), &supervisor.id()),
                )
                .unwrap();
                assert!(stop_requested());
                // Only this worker's agent.
                control::with_agent("other", || assert!(!stop_requested()));
            })
        });
        assert!(!control.stopped());
    }

    #[test]
    fn controlled_stop_joins_in_flight_work_before_returning() {
        in_flight_case(false);
    }

    fn in_flight_case(fail_readiness: bool) {
        let (dir, agent, how) = saved_idle_agent();
        let control = Control::default();
        let (entered, reading) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let released = std::sync::Arc::new(Mutex::new(released));
        let (waited, waits) = std::sync::mpsc::channel();
        let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make = |_: &str| IdleMail {
            control: control.clone(),
            waited: waited.clone(),
            blocked_read: Some(BlockedRead {
                entered: entered.clone(),
                released: released.clone(),
            }),
            live_mail: true,
            claims: claims.clone(),
            stop_on_wait: true,
            claim_error: mdkg_session::error::CODE_AGENT_FAILED,
        };
        std::thread::scope(|s| {
            // Both guards belong to the scope body, so they drop before
            // scope joins. Stop first, then disconnect the blocked read.
            let release = release;
            let _stop = StopOnDrop(control.clone());
            let (finished, returned) = std::sync::mpsc::channel();
            let make = &make;
            let dir = &dir;
            let worker_control = &control;
            s.spawn(move || {
                let result =
                    up_controlled(make, &dir.0, &[agent], &how, &|_, _| (), worker_control);
                let _ = finished.send(result);
            });
            reading.recv_timeout(STARTUP).expect("in-flight read");
            if fail_readiness {
                force_readiness_timeout();
            }
            control.request_stop();
            assert!(matches!(
                returned.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            drop(release);
            assert_eq!(
                returned.recv_timeout(STARTUP).expect("joined").expect("up"),
                [0]
            );
            assert!(
                waits.try_recv().is_err(),
                "stop must not start another wait"
            );
        });
        assert_eq!(claims.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn in_flight_readiness_timeout_cancels_before_joining() {
        bounded_timeout_test(
            "supervise::tests::in_flight_readiness_timeout_cancels_before_joining",
            || in_flight_case(true),
        );
    }

    #[test]
    fn worker_panic_stops_an_earlier_idle_sibling_and_returns_an_error() {
        bounded_test(
            "supervise::tests::worker_panic_stops_an_earlier_idle_sibling_and_returns_an_error",
            || {
                for controlled in [false, true] {
                    let (dir, agent, how) = saved_idle_agent();
                    let control = Control::default();
                    let (waited, observations) = std::sync::mpsc::channel();
                    let observations = Mutex::new(observations);
                    let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let mut second = agent.clone();
                    second.name = "panicking-worker".into();
                    let make = |name: &str| {
                        if name == second.name {
                            observations
                                .lock()
                                .unwrap()
                                .recv_timeout(STARTUP)
                                .expect("first worker waiting");
                            panic!("fixture worker failure");
                        }
                        IdleMail {
                            control: control.clone(),
                            waited: waited.clone(),
                            blocked_read: None,
                            live_mail: false,
                            claims: claims.clone(),
                            stop_on_wait: false,
                            claim_error: mdkg_session::error::CODE_AGENT_FAILED,
                        }
                    };
                    let agents = [agent, second.clone()];
                    let error = if controlled {
                        up_controlled(&make, &dir.0, &agents, &how, &|_, _| (), &control)
                    } else {
                        up(&make, &dir.0, &agents, &how, &|_, _| ())
                    }
                    .unwrap_err();
                    assert_eq!(error, worker_panicked(&second.name));
                    if controlled {
                        assert_eq!(control.failure(), Some(error));
                    }
                    assert_eq!(claims.load(std::sync::atomic::Ordering::Relaxed), 0);
                }
            },
        );
    }

    #[test]
    fn slots_return_capacity_after_unwind_and_cancel_waiters_on_stop() {
        let slots = Slots {
            free: Mutex::new(1),
            freed: Condvar::new(),
        };
        let control = Control::default();
        let panicked = std::panic::catch_unwind(|| {
            control::with_control(Some(&control), || {
                let _permit = slots.take().unwrap();
                panic!("fixture inside slot");
            });
        });
        assert!(panicked.is_err());
        assert_eq!(*slots.free.lock().unwrap(), 1);
        std::thread::scope(|scope| {
            // Drop the holder before scope joins, including readiness failure.
            let _held = slots.take().unwrap();
            let _stop = StopOnDrop(control.clone());
            let (entered, waiting) = std::sync::mpsc::channel();
            let (done, exited) = std::sync::mpsc::channel();
            let worker_control = &control;
            let worker_slots = &slots;
            scope.spawn(move || {
                control::with_control(Some(worker_control), || {
                    entered.send(()).unwrap();
                    let acquired = worker_slots.take().is_some();
                    let _ = done.send(acquired);
                })
            });
            waiting.recv_timeout(STARTUP).unwrap();
            control.request_stop();
            assert!(!exited.recv_timeout(STARTUP).expect("slot waiter cancelled"));
            assert_eq!(*slots.free.lock().unwrap(), 0);
        });
        assert_eq!(*slots.free.lock().unwrap(), 1);
    }

    #[test]
    fn fatal_stop_still_joins_in_flight_work_before_returning_error() {
        bounded_test(
            "supervise::tests::fatal_stop_still_joins_in_flight_work_before_returning_error",
            || {
                let (dir, agent, how) = saved_idle_agent();
                let control = Control::default();
                let (entered, reading) = std::sync::mpsc::channel();
                let reading = Mutex::new(reading);
                let (release, released) = std::sync::mpsc::channel::<()>();
                let released = std::sync::Arc::new(Mutex::new(released));
                let (waited, _) = std::sync::mpsc::channel();
                let claims = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let mut second = agent.clone();
                second.name = "panicking-worker".into();
                let make = |name: &str| {
                    if name == second.name {
                        reading
                            .lock()
                            .unwrap()
                            .recv_timeout(STARTUP)
                            .expect("active sibling");
                        panic!("fixture worker failure");
                    }
                    IdleMail {
                        control: control.clone(),
                        waited: waited.clone(),
                        blocked_read: Some(BlockedRead {
                            entered: entered.clone(),
                            released: released.clone(),
                        }),
                        live_mail: true,
                        claims: claims.clone(),
                        stop_on_wait: true,
                        claim_error: mdkg_session::error::CODE_AGENT_FAILED,
                    }
                };
                std::thread::scope(|scope| {
                    let release = release;
                    let _stop = StopOnDrop(control.clone());
                    let (finished, returned) = std::sync::mpsc::channel();
                    let make = &make;
                    let worker_control = &control;
                    let dir = &dir;
                    let agents = [agent, second.clone()];
                    scope.spawn(move || {
                        let result =
                            up_controlled(make, &dir.0, &agents, &how, &|_, _| (), worker_control);
                        let _ = finished.send(result);
                    });
                    let deadline = std::time::Instant::now() + STARTUP;
                    while control.failure().is_none() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "fatal stop not published"
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(matches!(
                        returned.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ));
                    drop(release);
                    assert_eq!(
                        returned.recv_timeout(STARTUP).unwrap().unwrap_err(),
                        worker_panicked(&second.name)
                    );
                });
                assert_eq!(claims.load(std::sync::atomic::Ordering::Relaxed), 0);
            },
        );
    }
}
