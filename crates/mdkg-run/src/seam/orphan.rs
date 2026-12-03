//! Before a turn of an actor starts, its earlier turns that may still run
//! hold it (part 2 of the idle-cost design, reader 3; DECISIONS D2 (a) and
//! D3, 2026-11-11). Whatever the claim path, with the run lease taken, the
//! actor's live-turn records are listed and classified
//! ([`classify::sweep`], which removes the gone ones):
//!
//! - a running one (its launcher's lock held, or orphaned: its harness runs
//!   with no launcher) starts no turn. One `run.harness_orphaned` fault goes
//!   to `reports_to`, naming the pid. The supervisor checks again every 2 s
//!   with signal 0 to the pid and its group (system calls, no process),
//!   and reads the process table once every 30 s. At an orphan's
//!   `deadline_ms` it stops the verified group as the runner would have:
//!   TERM, a grace, then KILL, reading the process table before each
//!   signal. An orphan with no deadline runs until it ends or the operator
//!   stops it (D2's case (c));
//! - an uncertain one starts no turn either: one fault of the same code,
//!   and the operator decides. It's read again every 30 s.
//!
//! When none is left the fault is cleared and the turn goes on, reading its
//! mail afresh. A stop request ends the wait with no turn started. Only a
//! supervisor waits; a one-shot run is refused at once.
//!
//! What fails is tried again rather than taken as done (review of
//! 2935243d): a turns folder or record that can't be read admits no turn
//! (the first read refuses it; a later one keeps the turn held), a fault
//! that wasn't sent is sent again at the next table read, a deadline stop
//! that couldn't verify the group before KILL is tried again at the next
//! check, and a clear that failed is tried again before the turn starts.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, Signal};

use mdkg_session::error::{CODE_HARNESS_ORPHANED, RunError};
use mdkg_session::seam::classify::{self, Table, TurnState};
use mdkg_session::seam::live::{LiveProcess, LiveRecord};

/// What a fault for a held turn reports as cleared by.
pub const CLEARS: &str = "the agent's earlier harness ends";

/// How often the wait looks, and how long a stopped group has.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cadence {
    /// Signal 0 to an orphan's pid and group, and its launcher's lock.
    pub check: Duration,
    /// One process-table read: each record classified again.
    pub verify: Duration,
    /// Between TERM and KILL at a deadline.
    pub grace: Duration,
    /// The run lease's renewal.
    pub renew: Duration,
}

impl Cadence {
    pub(crate) fn new(renew: Duration) -> Self {
        Self {
            check: Duration::from_secs(2),
            verify: Duration::from_secs(30),
            grace: Duration::from_secs(2),
            renew,
        }
    }
}

/// Where a held turn is reported.
pub(crate) trait Report {
    /// One fault for `record`, held in `state`; whether it was sent.
    fn raise(&mut self, record: &LiveRecord, state: TurnState) -> bool;
    /// The held turns ended: the faults raised for them are cleared;
    /// whether they were.
    fn clear(&mut self) -> bool;
    /// The run lease, renewed while the wait lasts.
    fn renew(&mut self) -> Result<(), RunError>;
}

/// How a wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// Nothing held the turn.
    Clear,
    /// Earlier turns held it, and have ended.
    Waited,
    /// A stop was asked for while they ran.
    Stopped,
}

/// Waits until none of `actor`'s records in `common` may still run: see
/// the module's text. `stop` is asked between looks.
pub(crate) fn hold(
    common: &Path,
    actor: &str,
    report: &mut dyn Report,
    cadence: &Cadence,
    stop: &dyn Fn() -> bool,
) -> Result<Held, RunError> {
    let (mut left, removed) = classify::sweep_counted(common, actor).map_err(unreadable)?;
    if left.is_empty() {
        // A gone record is a turn that ended unseen: a fault an earlier
        // wait raised for it (one stopped, or whose supervisor crashed) is
        // cleared now, once (review of deb1d50d). Only after a crash or a
        // stop, so an idle admission does no mail work.
        if removed > 0 {
            report.clear();
        }
        return Ok(Held::Clear);
    }
    let mut raised = BTreeSet::new();
    let mut stopping = BTreeSet::new();
    let mut verified = Instant::now();
    let mut renewed = Instant::now();
    // Faults are sent at the start and again after each table read, for
    // the held turns whose fault wasn't sent yet.
    let mut send = true;
    let mut warned = false;
    loop {
        if std::mem::take(&mut send) {
            for (_, record, state) in &left {
                if !raised.contains(&record.turn_id) && report.raise(record, *state) {
                    raised.insert(record.turn_id.clone());
                }
            }
        }
        if stop() {
            return Ok(Held::Stopped);
        }
        let now = mdkg_format::time::now_ms();
        let mut look = verified.elapsed() >= cadence.verify;
        for (_, record, state) in &left {
            let due = *state == TurnState::Orphaned && record.deadline_ms.is_some_and(|d| now >= d);
            // Stopped once: a group that wasn't stopped (the table
            // couldn't be read before TERM or KILL, or its leader isn't
            // the recorded process) is tried again at the next check.
            if let (true, Some(process)) = (due, &record.process)
                && !stopping.contains(&record.turn_id)
            {
                if stop_group(process, cadence.grace, &|| Table::read().ok()) {
                    stopping.insert(record.turn_id.clone());
                }
                look = true;
            }
            look |= ended(common, record, *state, stopping.contains(&record.turn_id));
        }
        if look {
            match classify::sweep(common, actor) {
                Ok(now) => left = now,
                // Unread, the turns stay as last read: still held.
                Err(e) if !std::mem::replace(&mut warned, true) => {
                    eprintln!("warning: {}", unreadable(e).message);
                }
                Err(_) => {}
            }
            verified = Instant::now();
            send = true;
            // A clear that fails is tried again at the next table read.
            if left.is_empty() && report.clear() {
                return Ok(Held::Waited);
            }
        }
        if renewed.elapsed() >= cadence.renew {
            report.renew()?;
            renewed = Instant::now();
        }
        if pause(cadence.check, stop) {
            return Ok(Held::Stopped);
        }
    }
}

/// The error of a turns folder or record that can't be read.
pub(crate) fn unreadable(e: std::io::Error) -> RunError {
    RunError::io(
        "can't read the agent's earlier turns, so no turn starts until they can be read",
        e,
    )
}

/// Sleeps `period` unless `stop` says to stop first, asking it every
/// 200 ms; whether it stopped.
fn pause(period: Duration, stop: &dyn Fn() -> bool) -> bool {
    let until = Instant::now() + period;
    loop {
        if stop() {
            return true;
        }
        let now = Instant::now();
        if now >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200).min(until - now));
    }
}

/// Whether a cheap look says `record`'s turn may have ended, so the table
/// is read now: its launcher let its lock go, or an orphan's pid and
/// group are both gone. An uncertain record waits for the next read,
/// unless this wait `stopped` its group: a member it forked as the KILL
/// went out can outlive its leader for a moment.
fn ended(common: &Path, record: &LiveRecord, state: TurnState, stopped: bool) -> bool {
    let gone = || {
        record
            .process
            .as_ref()
            .is_some_and(|p| no_such(p.pid, false) && no_such(p.group, true))
    };
    match state {
        TurnState::Live => !record
            .mark
            .as_deref()
            .is_some_and(|m| classify::lock_held(common, m)),
        TurnState::Orphaned => gone(),
        TurnState::Uncertain => stopped && gone(),
        TurnState::Gone => false,
    }
}

/// Whether signal 0 finds no process `pid` (or no group, with `group`).
/// Only "no such process" counts: a process another user owns still runs.
fn no_such(pid: u32, group: bool) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    let result = if group {
        rustix::process::test_kill_process_group(pid)
    } else {
        rustix::process::test_kill_process(pid)
    };
    result == Err(Errno::SRCH)
}

/// Stops `process`'s group at its turn's deadline, as the runner would
/// have: TERM, up to `grace` for it to end, then KILL. Before each signal
/// the table is read again, and the group is signalled only while its
/// leader is the recorded process (pid and start time), or the leader has
/// ended and no process has its pid while the group still has members (a
/// group id isn't reused while its group lives). Whether it's done: the
/// group ended after TERM, or KILL went out. A group that couldn't be
/// verified before either signal isn't done, and is tried again.
pub(crate) fn stop_group(
    process: &LiveProcess,
    grace: Duration,
    table: &dyn Fn() -> Option<Table>,
) -> bool {
    let Some(group) = i32::try_from(process.group).ok().and_then(Pid::from_raw) else {
        return false;
    };
    let ours = |table: Option<Table>, first: bool| {
        table.is_some_and(|t| {
            let leader = process.pid == process.group && t.verified(process);
            let leaderless =
                !first && t.get(process.group).is_none() && t.group_runs(process.group, None);
            leader || leaderless
        })
    };
    if !ours(table(), true) {
        return false;
    }
    let _ = rustix::process::kill_process_group(group, Signal::TERM);
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if no_such(process.group, true) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if no_such(process.group, true) {
        return true;
    }
    if ours(table(), false) {
        let _ = rustix::process::kill_process_group(group, Signal::KILL);
        return true;
    }
    false
}

/// The fault for a held turn of `name`, to `reports_to`: its occurrence is
/// the held turn, so a restarted supervisor's is the same fault.
pub(crate) fn fault(
    name: &str,
    reports_to: &str,
    record: &LiveRecord,
    state: TurnState,
) -> crate::fault::Fault {
    use mdkg_format::program::BIN;
    let what = match &record.process {
        Some(p) => format!("its harness, pid {} (group {}),", p.pid, p.group),
        None => "a harness".into(),
    };
    let then = match (state, record.deadline_ms) {
        (TurnState::Uncertain, _) => format!(
            "can't be shown running or gone (a pid or group may have been reused): \
             check it, and stop the group yourself if it's that turn's; this supervisor \
             reads again every 30 s and starts the turn once it reads as gone; \
             `{BIN} agents status {name}` shows it"
        ),
        (_, Some(deadline)) => format!(
            "still runs an earlier turn: this supervisor starts no turn until it ends, \
             and stops its group at the turn's deadline, {}; `{BIN} agents status {name}` \
             shows it",
            mdkg_format::time::rfc3339_ms(deadline)
        ),
        (_, None) => format!(
            "still runs an earlier turn, which has no deadline: this supervisor starts no \
             turn until it ends; stop its group yourself if it shouldn't finish; \
             `{BIN} agents status {name}` shows it"
        ),
    };
    let mut fault = crate::fault::Fault::new(
        name,
        CODE_HARNESS_ORPHANED,
        &record.turn_id,
        vec![reports_to.to_string()],
        CLEARS,
        format!("{what} {then}"),
    );
    fault.turn_id = Some(record.turn_id.clone());
    fault
}

/// The refusal of a turn that held turns kept from starting: a one-shot
/// run's at once, a supervisor's when it was asked to stop. It sends no
/// fault (DECISION, 2026-11-12): whoever ran the one-shot gets the code
/// itself, and a supervisor that waits later sends the one fault, under
/// the held turn's id. It names each held turn's id, state and pid, and
/// carries each as data in its facts (`turns`), as `agents status --json`
/// lists it in `harness_turns`.
pub(crate) fn refusal(held: &[(std::path::PathBuf, LiveRecord, TurnState)]) -> RunError {
    let turns: Vec<String> = held
        .iter()
        .map(|(_, r, s)| {
            let pid = r
                .process
                .as_ref()
                .map(|p| format!(", harness pid {} (group {})", p.pid, p.group))
                .unwrap_or_default();
            format!(
                "turn {} ({}{pid})",
                mdkg_session::digest::clean(&r.turn_id),
                s.as_str()
            )
        })
        .collect();
    let named = if turns.is_empty() {
        String::new()
    } else {
        format!(": {}", turns.join("; "))
    };
    let mut error = RunError::failure(
        CODE_HARNESS_ORPHANED,
        format!("an earlier turn of this agent may still run{named}; no turn started"),
    )
    .with_hint(format!(
        "`{} agents status <agent> --json` gives each held turn's id, state and pid as \
         `harness_turns`; a supervisor waits for it to end",
        mdkg_format::program::BIN
    ));
    error.facts = Some(Box::new(mdkg_format::Facts {
        armed_for_secs: None,
        turns: held
            .iter()
            .map(|(_, r, s)| mdkg_session::seam::classify::HarnessTurn::of(r, *s).fact())
            .collect(),
    }));
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Seen {
        raised: Vec<(String, TurnState)>,
        cleared: usize,
        renewed: usize,
        /// Sends and clears that fail before one succeeds, and their count.
        fail_raise: usize,
        fail_clear: usize,
        tried: usize,
        clear_failed: usize,
        /// `renewed` and `tried` as another thread sees them while the
        /// wait runs, so a test waits on them instead of a fixed sleep.
        renewals: Arc<AtomicUsize>,
        tries: Arc<AtomicUsize>,
    }

    impl Report for Seen {
        fn raise(&mut self, record: &LiveRecord, state: TurnState) -> bool {
            self.tried += 1;
            self.tries.fetch_add(1, Ordering::SeqCst);
            if self.fail_raise > 0 {
                self.fail_raise -= 1;
                return false;
            }
            self.raised.push((record.turn_id.clone(), state));
            true
        }
        fn clear(&mut self) -> bool {
            if self.fail_clear > 0 {
                self.fail_clear -= 1;
                self.clear_failed += 1;
                return false;
            }
            self.cleared += 1;
            true
        }
        fn renew(&mut self) -> Result<(), RunError> {
            self.renewed += 1;
            self.renewals.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Waits until `reached` holds, up to 10 s; a loaded machine starts the
    /// wait late, so a fixed sleep can end before what a test counts.
    fn until(what: &str, reached: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !reached() {
            assert!(Instant::now() < end, "not reached in 10 s: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn fast() -> Cadence {
        Cadence {
            check: Duration::from_millis(100),
            verify: Duration::from_secs(30),
            grace: Duration::from_millis(500),
            renew: Duration::from_millis(250),
        }
    }

    /// A process in a group of its own, killed and reaped when dropped.
    struct Group(std::process::Child);
    impl Drop for Group {
        fn drop(&mut self) {
            let pid = Pid::from_raw(self.0.id() as i32).unwrap();
            let _ = rustix::process::kill_process_group(pid, Signal::KILL);
            let _ = self.0.wait();
        }
    }

    fn group(script: &str) -> Group {
        Group(
            std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }

    fn started(pid: u32) -> String {
        let table = Table::read().unwrap();
        table.get(pid).expect("in the table").started.clone()
    }

    /// A common folder with one orphaned record of `coder` (no marker, so
    /// no lock), naming `pid`'s group.
    fn fixture(pid: u32, deadline_ms: Option<u64>) -> (PathBuf, PathBuf) {
        let common = std::env::temp_dir().join(format!("mdkg-orphan-{}", uuid::Uuid::now_v7()));
        let turns = mdkg_session::hooks::dir(&common).join("turns");
        std::fs::create_dir_all(&turns).unwrap();
        let here = classify::Here::now();
        let record = LiveRecord {
            schema: mdkg_session::seam::live::SCHEMA.into(),
            turn_id: "turn-1".into(),
            actor: "coder".into(),
            worktree: common.clone(),
            harness: "claude".into(),
            process: Some(LiveProcess {
                pid,
                started: started(pid),
                group: pid,
            }),
            mark: Some("mark-1".into()),
            launcher: None,
            host: here.host.clone(),
            boot_id: here.boot.clone(),
            deadline_ms,
        };
        let path = turns.join("turn-1.seam");
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        (common, path)
    }

    /// An orphan holds the turn: one fault, the lease renewed while it
    /// runs, and when it ends the record is removed, the fault cleared,
    /// and the turn goes on within a check.
    #[test]
    fn an_orphan_holds_the_turn_until_it_ends() {
        let harness = group("sleep 30");
        let pid = harness.0.id();
        let (common, record) = fixture(pid, None);
        let killed = std::sync::atomic::AtomicBool::new(false);
        let renewals = Arc::new(AtomicUsize::new(0));
        let (seen, ended) = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let mut seen = Seen {
                    renewals: renewals.clone(),
                    ..Seen::default()
                };
                let before = mdkg_git::children::spawned_here();
                // The children this thread has started, as SPAWNCOUNT
                // counts them, at each look while the harness runs.
                let samples = std::cell::RefCell::new(Vec::new());
                let sample = || {
                    if !killed.load(std::sync::atomic::Ordering::SeqCst) {
                        samples
                            .borrow_mut()
                            .push(mdkg_git::children::spawned_here() - before);
                    }
                    false
                };
                let held = hold(&common, "coder", &mut seen, &fast(), &sample);
                // While it runs, its checks start no process, and neither
                // does the first classification's table read: the table is
                // read in place.
                let samples = samples.into_inner();
                assert!(samples.len() >= 3, "{samples:?}");
                assert!(samples.iter().all(|&n| n == 0), "{samples:?}");
                (held, seen, Instant::now())
            });
            // Two renewals while it runs, then the harness ends.
            until("two renewals", || renewals.load(Ordering::SeqCst) >= 2);
            assert!(record.is_file(), "held while it runs");
            killed.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(harness);
            let at = Instant::now();
            let (held, seen, done) = waiter.join().unwrap();
            assert_eq!(held.unwrap(), Held::Waited);
            (seen, done - at)
        });
        // Within a few 100 ms checks; loose for a loaded machine.
        assert!(ended < Duration::from_secs(5), "{ended:?}");
        assert_eq!(seen.raised, [("turn-1".to_string(), TurnState::Orphaned)]);
        assert_eq!(seen.cleared, 1);
        assert!(seen.renewed >= 2, "{}", seen.renewed);
        assert!(!record.exists());
        std::fs::remove_dir_all(common).unwrap();
    }

    /// At its deadline an orphan's verified group is stopped: TERM first,
    /// and KILL after the grace for one that ignores it.
    #[test]
    fn an_orphan_is_stopped_at_its_deadline_and_a_term_ignorer_is_killed() {
        for ignore in [false, true] {
            let script = if ignore {
                "trap '' TERM; while :; do sleep 0.05; done"
            } else {
                "sleep 30"
            };
            let harness = group(script);
            let pid = harness.0.id();
            std::thread::sleep(Duration::from_millis(100));
            let deadline = mdkg_format::time::now_ms() + 300;
            let (common, record) = fixture(pid, Some(deadline));
            let mut seen = Seen::default();
            let at = Instant::now();
            // The group's leader is reaped by its parent, this test: a
            // thread waits on it, as init would for a true orphan.
            let mut harness = harness;
            let reaper = std::thread::spawn(move || {
                let _ = harness.0.wait();
                harness
            });
            let held = hold(&common, "coder", &mut seen, &fast(), &|| false).unwrap();
            assert_eq!(held, Held::Waited, "ignore TERM: {ignore}");
            // The deadline, the 0.5 s grace and a few checks; loose for a
            // loaded machine.
            let took = at.elapsed();
            assert!(took < Duration::from_secs(15), "{took:?}");
            assert!(no_such(pid, true), "the group is gone");
            assert_eq!(seen.raised.len(), 1);
            assert_eq!(seen.cleared, 1);
            assert!(!record.exists());
            drop(reaper.join().unwrap());
            std::fs::remove_dir_all(common).unwrap();
        }
    }

    /// A stop request ends the wait with the record kept and no clear.
    #[test]
    fn a_stop_ends_the_wait_and_keeps_the_record() {
        let harness = group("sleep 30");
        let (common, record) = fixture(harness.0.id(), None);
        let mut seen = Seen::default();
        let asked = Instant::now();
        let stop = || asked.elapsed() > Duration::from_millis(300);
        let held = hold(&common, "coder", &mut seen, &fast(), &stop).unwrap();
        assert_eq!(held, Held::Stopped);
        assert!(asked.elapsed() < Duration::from_secs(2));
        assert_eq!(seen.raised.len(), 1);
        assert_eq!(seen.cleared, 0);
        assert!(record.is_file());
        drop(harness);
        std::fs::remove_dir_all(common).unwrap();
    }

    /// The group is signalled only while its leader is the recorded
    /// process: a reused pid (another start time) is never hit.
    #[test]
    fn a_group_whose_leader_has_another_start_time_is_not_signalled() {
        let harness = group("sleep 30");
        let pid = harness.0.id();
        let process = LiveProcess {
            pid,
            started: "Thu Jan  1 00:00:00 1970".into(),
            group: pid,
        };
        assert!(!stop_group(&process, Duration::from_millis(100), &|| {
            Table::read().ok()
        }));
        assert!(!no_such(pid, false), "it still runs");
        // No table: nothing is signalled.
        let process = LiveProcess {
            started: started(pid),
            ..process
        };
        assert!(!stop_group(&process, Duration::from_millis(100), &|| None));
        assert!(!no_such(pid, false), "it still runs");
        drop(harness);
    }

    /// A fault that wasn't sent is sent again at the next table read, and a
    /// clear that failed is tried again before the turn starts (review of
    /// 2935243d).
    #[test]
    fn a_fault_or_a_clear_that_failed_is_tried_again() {
        let harness = group("sleep 30");
        let (common, record) = fixture(harness.0.id(), None);
        let cadence = Cadence {
            verify: Duration::from_millis(300),
            ..fast()
        };
        let mut seen = Seen {
            fail_raise: 1,
            fail_clear: 1,
            ..Seen::default()
        };
        let tries = seen.tries.clone();
        let held = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| hold(&common, "coder", &mut seen, &cadence, &|| false));
            // The fault is sent again at a table read while it runs.
            until("a second send", || tries.load(Ordering::SeqCst) >= 2);
            drop(harness);
            waiter.join().unwrap()
        });
        assert_eq!(held.unwrap(), Held::Waited);
        assert_eq!(seen.tried, 2, "sent again once");
        assert_eq!(seen.raised, [("turn-1".to_string(), TurnState::Orphaned)]);
        assert_eq!((seen.clear_failed, seen.cleared), (1, 1));
        assert!(!record.exists());
        std::fs::remove_dir_all(common).unwrap();
    }

    /// A turns folder that can't be read admits no turn.
    #[test]
    fn an_unreadable_turns_folder_admits_nothing() {
        let common = std::env::temp_dir().join(format!("mdkg-orphan-{}", uuid::Uuid::now_v7()));
        let hooks = mdkg_session::hooks::dir(&common);
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("turns"), "").unwrap();
        let mut seen = Seen::default();
        let e = hold(&common, "coder", &mut seen, &fast(), &|| false).unwrap_err();
        assert_eq!(e.code, mdkg_session::error::CODE_IO);
        assert_eq!(seen.tried, 0);
        std::fs::remove_dir_all(common).unwrap();
    }

    /// A deadline stop whose table read before KILL fails isn't done: the
    /// group still runs, and the next try kills it (review of 2935243d).
    #[test]
    fn a_stop_that_cannot_verify_before_kill_is_not_done() {
        // The shell says when its trap is set, so TERM can't come first on
        // a loaded machine.
        let ready =
            std::env::temp_dir().join(format!("mdkg-orphan-ready-{}", uuid::Uuid::now_v7()));
        let harness = group(&format!(
            "trap '' TERM; : > '{}'; while :; do sleep 0.05; done",
            ready.display()
        ));
        let pid = harness.0.id();
        let until = Instant::now() + Duration::from_secs(30);
        while !ready.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ready.exists(), "the trap is set");
        let _ = std::fs::remove_file(&ready);
        let process = LiveProcess {
            pid,
            started: started(pid),
            group: pid,
        };
        let mut harness = harness;
        let reaper = std::thread::spawn(move || {
            let _ = harness.0.wait();
            harness
        });
        let reads = std::cell::Cell::new(0);
        let once = || {
            reads.set(reads.get() + 1);
            (reads.get() == 1).then(|| Table::read().ok()).flatten()
        };
        assert!(!stop_group(&process, Duration::from_millis(300), &once));
        assert_eq!(reads.get(), 2, "read before TERM and before KILL");
        assert!(!no_such(pid, true), "it ignored TERM and runs on");
        assert!(stop_group(&process, Duration::from_millis(300), &|| {
            Table::read().ok()
        }));
        drop(reaper.join().unwrap());
        // The leader is reaped; a member killed with it can stay in the
        // group until its new parent reaps it, so the group is polled.
        let until = Instant::now() + Duration::from_secs(10);
        while !no_such(pid, true) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(no_such(pid, true), "killed");
    }

    /// A record that names neither this boot nor this host is uncertain:
    /// it holds the turn with its fault, and no signal is sent, even past
    /// its deadline.
    #[test]
    fn an_uncertain_record_holds_the_turn_and_is_never_signalled() {
        let harness = group("sleep 30");
        let pid = harness.0.id();
        let (common, record) = fixture(pid, Some(mdkg_format::time::now_ms()));
        let mut far: LiveRecord = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        far.host = Some("elsewhere".into());
        far.boot_id = Some("boot-elsewhere".into());
        std::fs::write(&record, serde_json::to_vec(&far).unwrap()).unwrap();
        let mut seen = Seen::default();
        let asked = Instant::now();
        let stop = || asked.elapsed() > Duration::from_millis(600);
        let held = hold(&common, "coder", &mut seen, &fast(), &stop).unwrap();
        assert_eq!(held, Held::Stopped);
        assert_eq!(seen.raised, [("turn-1".to_string(), TurnState::Uncertain)]);
        assert!(record.is_file());
        assert!(!no_such(pid, false), "never signalled");
        drop(harness);
        std::fs::remove_dir_all(common).unwrap();
    }

    /// A gone record of the actor's (its wait stopped, or its supervisor
    /// crashed, and its harness ended since) is removed and its fault
    /// cleared, with no wait (review of deb1d50d).
    #[test]
    fn a_gone_record_clears_its_fault() {
        let harness = group("sleep 30");
        let (common, record) = fixture(harness.0.id(), None);
        drop(harness);
        let mut seen = Seen::default();
        let held = hold(&common, "coder", &mut seen, &fast(), &|| false).unwrap();
        assert_eq!(held, Held::Clear);
        assert!(seen.raised.is_empty());
        assert_eq!(seen.cleared, 1);
        assert!(!record.exists());
        // The next admission finds nothing and clears nothing.
        let held = hold(&common, "coder", &mut seen, &fast(), &|| false).unwrap();
        assert_eq!(held, Held::Clear);
        assert_eq!(seen.cleared, 1);
        std::fs::remove_dir_all(common).unwrap();
    }

    /// Nothing of the actor's: no wait, nothing raised.
    #[test]
    fn no_record_holds_nothing() {
        let common = std::env::temp_dir().join(format!("mdkg-orphan-{}", uuid::Uuid::now_v7()));
        let mut seen = Seen::default();
        let before = mdkg_git::children::spawned_here();
        let held = hold(&common, "coder", &mut seen, &fast(), &|| false).unwrap();
        assert_eq!(held, Held::Clear);
        assert!(seen.raised.is_empty());
        // An idle supervisor's turn with no earlier turn running: one folder
        // listing, no process.
        assert_eq!(mdkg_git::children::spawned_here(), before);
        // The same with records of other actors and none of its own.
        let harness = group("sleep 30");
        let (other, _) = fixture(harness.0.id(), None);
        let before = mdkg_git::children::spawned_here();
        let held = hold(&other, "reviewer", &mut seen, &fast(), &|| false).unwrap();
        assert_eq!(held, Held::Clear);
        assert_eq!(mdkg_git::children::spawned_here(), before);
        drop(harness);
        std::fs::remove_dir_all(other).unwrap();
    }

    /// The fault names the pid and what the supervisor does, and its id is
    /// the held turn's, so a restarted supervisor's is the same.
    #[test]
    fn the_fault_names_the_pid_and_its_id_is_the_turns() {
        let record = LiveRecord {
            schema: mdkg_session::seam::live::SCHEMA.into(),
            turn_id: "turn-9".into(),
            actor: "coder".into(),
            worktree: PathBuf::from("/w"),
            harness: "codex".into(),
            process: Some(LiveProcess {
                pid: 4242,
                started: "x".into(),
                group: 4242,
            }),
            mark: None,
            launcher: None,
            host: None,
            boot_id: None,
            deadline_ms: Some(1_800_000_000_000),
        };
        // A one-shot's refusal names the held turn and its pid, and sends
        // nothing.
        let refused = refusal(&[(PathBuf::from("r"), record.clone(), TurnState::Orphaned)]);
        assert_eq!(refused.code, CODE_HARNESS_ORPHANED);
        // The held turn as data, as `agents status --json` lists it.
        assert_eq!(
            refused.facts.as_ref().expect("facts").turns,
            [mdkg_format::TurnFact {
                turn_id: "turn-9".into(),
                state: "orphaned".into(),
                pid: Some(4242),
                group: Some(4242),
                deadline: Some(mdkg_format::time::rfc3339_ms(1_800_000_000_000)),
                code: Some(CODE_HARNESS_ORPHANED.into()),
            }]
        );
        assert!(
            refused
                .message
                .contains("turn turn-9 (orphaned, harness pid 4242 (group 4242))"),
            "{}",
            refused.message
        );
        assert!(
            refused
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("harness_turns")),
            "{:?}",
            refused.hint
        );
        let a = fault("coder", "lead", &record, TurnState::Orphaned);
        let b = fault("coder", "lead", &record, TurnState::Orphaned);
        assert_eq!(a.fault_id, b.fault_id);
        assert_eq!(a.code, CODE_HARNESS_ORPHANED);
        assert_eq!(a.to, ["lead"]);
        assert_eq!(a.turn_id.as_deref(), Some("turn-9"));
        assert!(a.suggested.contains("pid 4242"), "{}", a.suggested);
        assert!(a.suggested.contains("deadline"), "{}", a.suggested);
        let none = LiveRecord {
            deadline_ms: None,
            ..record.clone()
        };
        let c = fault("coder", "lead", &none, TurnState::Orphaned);
        assert!(c.suggested.contains("no deadline"), "{}", c.suggested);
        let u = fault("coder", "lead", &record, TurnState::Uncertain);
        assert!(u.suggested.contains("can't be shown"), "{}", u.suggested);
        let refused = refusal(&[(PathBuf::new(), record, TurnState::Uncertain)]);
        assert_eq!(refused.code, CODE_HARNESS_ORPHANED);
        assert!(
            refused
                .message
                .contains("turn-9 (uncertain, harness pid 4242"),
            "{}",
            refused.message
        );
    }
}
