//! Cooperative stop at loop boundaries, with progress carried across exec.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::registry::{AgentState, Registered};
use mdkg_session::RunError;
use mdkg_session::progress::Progress;

#[derive(Debug, Default)]
struct Shared {
    stopped: bool,
    failure: Option<RunError>,
    progress: BTreeMap<String, Progress>,
    /// The registered supervisor, whose agents `agents stop` drains one
    /// at a time.
    supervisor: Option<Arc<Registered>>,
    /// A flag a signal handler sets ([`Control::stop_on`]): read on every
    /// [`Control::stopped`], so a stop is seen as soon as the handler runs.
    external: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Why each agent's worker returned, when it said ([`note_end`]).
    ends: BTreeMap<String, End>,
    /// What a long-running watch restarts on, read again before each turn
    /// is admitted ([`admit_turn`]).
    watch: Option<Arc<super::reload::Watch>>,
    /// The first reason that check found: the watch drains and re-execs.
    restart: Option<super::reload::Reason>,
    /// The supervisor's `draining` event is recorded ([`Control::note_draining`]).
    draining: bool,
    /// What a stop rings ([`Control::rings`]); none: waits ask their stop
    /// every 200 ms, as before the ring.
    ring: Option<Ring>,
}

/// What a stop rings, so every wait of the supervisor wakes at once: the
/// doorbell of the store its mail waits block on, and the watcher's own
/// socket (`agents up`'s, which SIGTERM's handler also rings).
#[derive(Debug, Clone)]
struct Ring {
    run_dir: std::path::PathBuf,
    /// The supervisor's agents, whose waits are armed for their mailboxes.
    agents: Vec<String>,
    watcher: Option<Arc<std::os::unix::net::UnixDatagram>>,
}

impl Ring {
    /// Never fails and never blocks: a full queue already holds a wake.
    fn ring(&self) {
        super::stop::ring(&self.run_dir, &self.agents);
        if let Some(watcher) = &self.watcher {
            let _ = watcher.send(&[1]);
        }
    }
}

/// Why a worker returned on its own, not on a stop: kept so the
/// supervisor's exit record names its own reason (#20977).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Its trigger is `manual`: a watch runs it no turns.
    Manual,
    /// It ran its `--max-turns`.
    Cap,
    /// The agent is no longer known.
    UnknownAgent,
    /// Its receiver mode changed (interactive to headless or back).
    ModeChanged,
}

impl Shared {
    /// Stopped by a request, or by the external flag (read each time).
    fn is_stopped(&self) -> bool {
        self.stopped
            || self
                .external
                .as_ref()
                .is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// Shared by the watcher and each supervisor thread. Stopping never signals
/// a harness or interrupts a queue reservation; workers finish that work and
/// return at the next loop boundary.
#[derive(Debug, Clone, Default)]
pub struct Control(Arc<(Mutex<Shared>, Condvar)>, Option<Duration>);

impl Control {
    pub fn from_progress(progress: BTreeMap<String, Progress>) -> Self {
        Self(
            Arc::new((
                Mutex::new(Shared {
                    stopped: false,
                    failure: None,
                    progress,
                    supervisor: None,
                    external: None,
                    ends: BTreeMap::new(),
                    watch: None,
                    restart: None,
                    ring: None,
                    draining: false,
                }),
                Condvar::new(),
            )),
            None,
        )
    }

    /// Supplies the doorbell safety interval for pauses under this control.
    pub fn with_wake_safety_poll(mut self, interval: Option<Duration>) -> Self {
        self.1 = interval;
        self
    }

    /// Lets each agent's worker drain on its own stop request
    /// ([`super::stop`]) and record its state in the supervisor's record.
    pub fn set_supervisor(&self, supervisor: Arc<Registered>) {
        self.0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .supervisor = Some(supervisor);
    }

    /// Why `agent`'s worker returned on its own, if it said.
    pub fn ended(&self, agent: &str) -> Option<End> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ends
            .get(agent)
            .copied()
    }

    pub fn supervisor(&self) -> Option<Arc<Registered>> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .supervisor
            .clone()
    }

    pub fn request_stop(&self) {
        let (shared, wake) = &*self.0;
        let ring = {
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.stopped = true;
            shared.ring.clone()
        };
        wake.notify_all();
        ring_now(ring);
    }

    /// Makes every stop ring ([`Ring`]): the doorbell of the store beside
    /// `run_dir`, for the waits armed for `agents` (the agents this
    /// supervisor runs) first, and `watcher`, a socket the watcher blocks on. The
    /// supervisor's waits then block until a ring, asking their stop after
    /// each wake rather than every 200 ms. Every way this control stops
    /// rings: a request, a failure, a restart found before a turn, and a
    /// drain request (`agents stop`, which rings after persisting it). A
    /// SIGTERM's handler rings `watcher`, which stops this control.
    pub fn rings(
        &self,
        run_dir: &std::path::Path,
        agents: &[String],
        watcher: Option<Arc<std::os::unix::net::UnixDatagram>>,
    ) {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner()).ring = Some(Ring {
            run_dir: run_dir.to_path_buf(),
            agents: agents.to_vec(),
            watcher,
        });
    }

    /// The store whose doorbell this control's stops ring, if they do.
    fn rung_store(&self) -> Option<std::path::PathBuf> {
        let ring = self
            .0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ring
            .clone();
        ring.and_then(|r| super::stop::store_beside(&r.run_dir))
    }

    /// Stops when `flag` is set (a SIGTERM handler's), with no copy step:
    /// every [`Control::stopped`] and [`stop_requested`] reads it, so no
    /// worker is admitted to a turn once the handler has run.
    pub fn stop_on(&self, flag: Arc<std::sync::atomic::AtomicBool>) {
        let (shared, wake) = &*self.0;
        shared.lock().unwrap_or_else(|e| e.into_inner()).external = Some(flag);
        wake.notify_all();
    }

    /// The room-supervisor lease renewed before a turn is admitted
    /// ([`super::room`]): one another holder took meanwhile (it lapsed
    /// while this supervisor was idle) stops this supervisor, which drains
    /// and fails; any other failure keeps the turn waiting, as an
    /// unreadable definition does.
    fn renew_room(&self) -> Admit {
        match super::room::renew() {
            Ok(()) => Admit::Yes,
            Err(e) if super::room::lost_to_another(&e) => {
                self.note_draining("room_lease");
                self.fail(e);
                Admit::Stop
            }
            Err(e) => Admit::Unreadable(e),
        }
    }

    /// Checks `watch` before admitting each turn ([`admit_turn`]).
    pub fn restart_on(&self, watch: Arc<super::reload::Watch>) {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner()).watch = Some(watch);
    }

    /// Why a check before a turn stopped this supervisor to restart, if
    /// one did.
    pub fn restart(&self) -> Option<super::reload::Reason> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restart
            .clone()
    }

    /// Reads the watch now. A change stops admitting work, as the
    /// watcher's own poll does, and is kept for [`Control::restart`]. An
    /// authority that can't be read is the error.
    fn stale(&self) -> Result<Option<super::reload::Reason>, RunError> {
        let Some(watch) = self
            .0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .watch
            .clone()
        else {
            return Ok(None);
        };
        // Read without the lock: a full read runs git.
        let Some(reason) = watch.changed_now()? else {
            return Ok(None);
        };
        let ring = {
            let (shared, wake) = &*self.0;
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.restart.get_or_insert(reason.clone());
            shared.stopped = true;
            wake.notify_all();
            shared.ring.clone()
        };
        ring_now(ring);
        // Readers see the drain a restart found here begins, as they do
        // one the watcher's poll finds.
        self.note_draining("restart");
        Ok(Some(reason))
    }

    /// Records the supervisor's `draining` event with `reason`, once: the
    /// watcher (a signal or a restart it polled) and the check before a
    /// turn ([`admit_turn`]) both call it, and only the first records.
    /// Best effort, like every lifecycle event.
    pub fn note_draining(&self, reason: &str) {
        let supervisor = {
            let mut shared = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
            if std::mem::replace(&mut shared.draining, true) {
                return;
            }
            shared.supervisor.clone()
        };
        if let Some(supervisor) = supervisor {
            super::events::warn(super::events::record(
                supervisor.run_dir(),
                &supervisor.id(),
                super::events::Kind::Draining,
                super::events::Note {
                    reason: Some(reason),
                    ..super::events::Note::default()
                },
            ));
        }
    }

    pub fn stopped(&self) -> bool {
        self.0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_stopped()
    }

    /// Stop admitting work and retain the first fatal reason. This differs
    /// from a normal binary-change stop: after draining, the caller must
    /// return this error and must not exec a replacement process.
    pub fn fail(&self, error: RunError) {
        let (shared, wake) = &*self.0;
        let ring = {
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.failure.get_or_insert(error);
            shared.stopped = true;
            shared.ring.clone()
        };
        wake.notify_all();
        ring_now(ring);
    }

    pub fn failure(&self) -> Option<RunError> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failure
            .clone()
    }

    pub fn progress(&self) -> BTreeMap<String, Progress> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .progress
            .clone()
    }

    /// Waits up to `duration`, waking on a stop, and on the agent's own
    /// stop request: at its ring when this control rings ([`Control::rings`]),
    /// else within [`DRAIN_POLL`].
    fn pause(&self, duration: Duration) {
        let until = std::time::Instant::now() + duration;
        if let Some(store) = self.rung_store() {
            let agent = AGENT.with(|a| a.borrow().clone());
            let stop = || self.stopped() || drain_requested();
            rung_wait(&store, agent.as_deref(), until, self.1, &stop);
            return;
        }
        let (shared, wake) = &*self.0;
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || drain_requested() {
                return;
            }
            let held = shared.lock().unwrap_or_else(|e| e.into_inner());
            let (held, _) = wake
                .wait_timeout_while(held, left.min(DRAIN_POLL), |s| !s.is_stopped())
                .unwrap_or_else(|e| e.into_inner());
            if held.is_stopped() {
                return;
            }
        }
    }
}

/// How often a pause looks for the agent's stop request, when stops don't
/// ring.
const DRAIN_POLL: Duration = Duration::from_millis(250);

fn ring_now(ring: Option<Ring>) {
    if let Some(ring) = ring {
        ring.ring();
    }
}

/// Blocks on the doorbell of `store`, armed for `agent`'s mailbox, until
/// `until` or `stop`, which it asks only when woken while it has a doorbell
/// ([`mdkg_api::wake::wait_for_mailbox_rung`]). For a wait whose
/// every stop rings ([`Control::rings`]). Whether it stopped.
pub(crate) fn rung_wait(
    store: &std::path::Path,
    agent: Option<&str>,
    until: std::time::Instant,
    safety_poll: Option<Duration>,
    stop: &dyn Fn() -> bool,
) -> bool {
    use mdkg_api::wake::{Waited, wait_for_mailbox_rung};
    let waited = wait_for_mailbox_rung(store, agent, until, safety_poll, stop, &mut |_| {}, || {
        Ok::<Option<()>, std::convert::Infallible>(None)
    });
    matches!(waited, Ok(Waited::Stopped))
}

/// Whether this thread's supervisor rings its stops ([`Control::rings`]):
/// its waits may then block until a ring. The store it rings, if so.
pub(crate) fn rung_store() -> Option<std::path::PathBuf> {
    CURRENT.with(|c| c.borrow().as_ref().and_then(Control::rung_store))
}

thread_local! {
    static CURRENT: RefCell<Option<Control>> = const { RefCell::new(None) };
    /// The agent this worker thread supervises.
    static AGENT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `run` as `agent`'s worker: [`stop_requested`] then also answers
/// for the agent's own stop request.
pub(crate) fn with_agent<T>(agent: &str, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            AGENT.with(|a| *a.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(AGENT.with(|a| a.replace(Some(agent.into()))));
    run()
}

/// This worker's agent and its supervisor, when both are known.
fn agent_supervisor() -> Option<(String, Arc<Registered>)> {
    let agent = AGENT.with(|a| a.borrow().clone())?;
    let supervisor = CURRENT.with(|c| c.borrow().as_ref().and_then(Control::supervisor))?;
    Some((agent, supervisor))
}

/// Whether `agents stop` asked this worker's supervisor to drain its agent.
pub fn drain_requested() -> bool {
    agent_supervisor().is_some_and(|(agent, supervisor)| {
        super::stop::requested(supervisor.run_dir(), &agent, &supervisor.id())
    })
}

/// Whether `agents stop --now` asked this worker's supervisor to interrupt
/// its agent's turn in flight. False outside a supervisor's worker.
pub fn stop_now_requested() -> bool {
    agent_supervisor().is_some_and(|(agent, supervisor)| {
        super::stop::now_requested(supervisor.run_dir(), &agent, &supervisor.id())
    })
}

/// Notes why this worker's agent is returning on its own ([`End`]).
pub(crate) fn note_end(end: End) {
    let Some(agent) = AGENT.with(|a| a.borrow().clone()) else {
        return;
    };
    CURRENT.with(|c| {
        if let Some(control) = c.borrow().as_ref() {
            control
                .0
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ends
                .insert(agent, end);
        }
    });
}

/// Whether this thread works for a supervisor (`agents up`), registered or
/// not, rather than for a one-shot run.
pub(crate) fn supervised() -> bool {
    CURRENT.with(|c| c.borrow().is_some())
}

/// The id of the supervisor this thread works for, if it registered.
pub fn supervisor_id() -> Option<String> {
    CURRENT
        .with(|c| c.borrow().as_ref().and_then(Control::supervisor))
        .map(|s| s.id())
}

/// Records this worker's agent's state in its supervisor's record, with
/// the number of the turn a `running` state starts.
///
/// `reason` is the diagnostic code a `running` state's event gives, when
/// its turn started with no mail.
pub(crate) fn set_state_for(
    state: AgentState,
    turn: Option<u64>,
    reason: Option<&str>,
    turn_id: Option<&str>,
) -> Result<(), RunError> {
    match agent_supervisor() {
        Some((agent, supervisor)) => supervisor.set_for(&agent, state, turn, reason, turn_id),
        None => Ok(()),
    }
}

/// Records a lifecycle event about this worker's agent, where it has a
/// registered supervisor; best effort.
pub(crate) fn note_event(kind: super::events::Kind, note: super::events::Note<'_>) {
    if let Some((agent, supervisor)) = agent_supervisor() {
        supervisor.event_note(kind, &agent, note);
    }
}

/// Records, once, in this thread's supervisor's record that it found the
/// store at a newer build's versions (`what`), for `agents status`. Without
/// a registered supervisor, nothing.
pub fn note_store_newer(what: &str) -> Result<(), RunError> {
    match CURRENT.with(|c| c.borrow().as_ref().and_then(Control::supervisor)) {
        Some(supervisor) => supervisor.note_store_newer(what),
        None => Ok(()),
    }
}

pub(crate) fn with_control<T>(control: Option<&Control>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Control>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CURRENT.with(|c| c.replace(control.cloned())));
    run()
}

/// Called only between turns/queue dispatches. Never use it to abort work
/// after a reminder reservation has been made. True on a stop of the whole
/// supervisor, and once `agents stop` asked it to drain this worker's agent.
pub fn stop_requested() -> bool {
    // A supervisor's worker past its spawn-rate guard stops the whole
    // supervisor (crate::spawn_guard): every loop and idle wait asks here.
    CURRENT.with(|c| {
        if let Some(control) = c.borrow().as_ref()
            && !control.stopped()
            && let Some(error) =
                crate::spawn_guard::tripped(AGENT.with(|a| a.borrow().clone()).as_deref())
                    .or_else(super::room::lost)
        {
            control.fail(error);
        }
    });
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(Control::stopped)) || drain_requested()
}

/// Whether this worker may start a turn now.
#[derive(Debug)]
pub(crate) enum Admit {
    /// No stop was asked, and its supervisor's committed definitions,
    /// binary and store are those it runs on.
    Yes,
    /// A stop was asked, or a change was found here. A change stops the
    /// supervisor, which finishes running turns and re-execs on the new
    /// definitions, so the mail that woke this worker starts its turn
    /// there.
    Stop,
    /// The committed definitions couldn't be read: the turn waits and is
    /// tried again, rather than starting from one that may be stale.
    Unreadable(RunError),
}

/// Called once per turn, just before it is admitted ([`Admit`]).
pub(crate) fn admit_turn() -> Admit {
    if stop_requested() {
        return Admit::Stop;
    }
    let Some(control) = CURRENT.with(|c| c.borrow().clone()) else {
        return Admit::Yes;
    };
    match control.stale() {
        Ok(None) => control.renew_room(),
        Ok(Some(_)) => Admit::Stop,
        Err(e) => Admit::Unreadable(e),
    }
}

/// Controlled waits have a thirty-second floor even with a short requested
/// poll interval. Local cancellation still notices stop/drain promptly.
pub fn wait_secs(requested: u64) -> u64 {
    CURRENT.with(|c| {
        if c.borrow().is_some() {
            requested.max(30)
        } else {
            requested
        }
    })
}

/// An idle wait's length: [`wait_secs`]'s floor, cut short by a loop
/// guard's next cooldown, rounded up to whole seconds and at least one. The
/// floor stays for idle waits (each wake of a receiver runs CLI children
/// and git), but a cooldown ends once per cooldown, so waking at its end
/// can't make a storm.
pub fn idle_wait_secs(requested: u64, cooldown: Option<Duration>) -> u64 {
    let floored = wait_secs(requested);
    cooldown.map_or(floored, |c| {
        let secs = u64::try_from(c.as_millis().div_ceil(1000)).unwrap_or(u64::MAX);
        floored.min(secs.max(1))
    })
}

/// Whether this supervisor must stop now: a stop was asked, or its reload
/// watch, read now, finds its definitions, binary or store changed. Reads
/// the committed definitions through git, so it is for rare signals only
/// (a mail look that found the store at another build's versions).
pub(crate) fn restart_due_now() -> bool {
    matches!(admit_turn(), Admit::Stop)
}

#[cfg(test)]
thread_local! {
    /// This thread's pauses, recorded instead of waited ([`recording_pauses`]).
    static PAUSES: RefCell<Option<Vec<Duration>>> = const { RefCell::new(None) };
}

/// Runs `run` with this thread's pauses recorded instead of waited, and
/// returns them in order (tests).
#[cfg(test)]
pub(crate) fn recording_pauses<T>(run: impl FnOnce() -> T) -> (T, Vec<Duration>) {
    PAUSES.with(|p| *p.borrow_mut() = Some(Vec::new()));
    let out = run();
    (
        out,
        PAUSES.with(|p| p.borrow_mut().take().unwrap_or_default()),
    )
}

/// Retry backoff that wakes immediately on a cooperative stop.
pub fn pause(duration: Duration) {
    #[cfg(test)]
    if PAUSES.with(|p| p.borrow_mut().as_mut().map(|v| v.push(duration)).is_some()) {
        return;
    }
    let control = CURRENT.with(|c| c.borrow().clone());
    match control {
        Some(c) => c.pause(duration),
        None => std::thread::sleep(duration),
    }
}

pub fn load_progress(agent: &str) -> Progress {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|c| c.progress().get(agent).copied())
            .unwrap_or_default()
    })
}

/// Update the in-process snapshot only. Durable callers must first persist
/// their progress and call `Control::fail` if persistence or its protocol fails;
/// this snapshot must never turn such an error into a successful drain/exec.
pub fn save_progress(agent: &str, progress: Progress) {
    CURRENT.with(|c| {
        if let Some(c) = c.borrow().as_ref() {
            c.0.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .progress
                .insert(agent.into(), progress);
        }
    });
}

#[cfg(test)]
pub(super) const STARTUP: Duration = Duration::from_secs(30);

/// Stop before the scope starts joining, even when a readiness assertion fails.
#[cfg(test)]
pub(super) struct StopOnDrop(pub(super) Control);

#[cfg(test)]
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.request_stop();
    }
}

#[cfg(test)]
pub(super) fn force_readiness_timeout() {
    let (_pending, ready) = std::sync::mpsc::channel::<()>();
    ready
        .recv_timeout(Duration::ZERO)
        .expect("forced readiness timeout");
}

/// A broken cleanup must fail this regression without hanging its parent suite.
#[cfg(test)]
pub(super) fn bounded_timeout_test(name: &str, test: impl FnOnce()) {
    bounded_test(name, || {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(test))
            .expect_err("the forced readiness failure must propagate");
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(message.contains("forced readiness timeout"), "{message}");
    });
}

#[cfg(test)]
pub(crate) fn bounded_test(name: &str, test: impl FnOnce()) {
    const CHILD: &str = "MDKG_TEST_CONTROL_TIMEOUT";
    if std::env::var(CHILD).is_ok_and(|v| v == name) {
        test();
        return;
    }
    let mut child = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", name, "--test-threads=1"])
        .env(CHILD, name)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("timeout regression child");
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child.wait_with_output().expect("child output");
                assert!(
                    status.success(),
                    "timeout regression child failed: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let stdout = String::from_utf8_lossy(&output.stdout);
                let mut summaries = stdout.lines().filter(|l| l.starts_with("test result: "));
                assert!(
                    summaries.next().is_some_and(|line| line.starts_with(
                        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;"
                    )) && summaries.next().is_none(),
                    "timeout regression child did not pass exactly one test: {stdout}"
                );
                return;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => {
                let _ = child.kill();
                let output = child.wait_with_output().expect("reap timeout child");
                panic!(
                    "timeout cleanup did not finish: {result:?}; {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// A set external flag (a SIGTERM handler's) stops the control at once,
    /// with no copy step, for `stopped()` and a worker's `stop_requested()`
    /// (review of 5d8b5299).
    #[test]
    fn an_external_flag_stops_at_once() {
        let control = Control::default();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        control.stop_on(flag.clone());
        assert!(!control.stopped());
        let seen = std::thread::scope(|s| {
            s.spawn(|| {
                with_control(Some(&control), || {
                    let before = stop_requested();
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    (before, stop_requested())
                })
            })
            .join()
            .unwrap()
        });
        assert_eq!(seen, (false, true));
        assert!(control.stopped());
    }

    use super::*;

    /// A wait whose stops ring asks its stop only when woken: over a quiet
    /// second, before its first block and after its deadline, not every
    /// 200 ms. A ring after the stop is set ends it at once.
    #[test]
    fn a_rung_wait_asks_its_stop_only_when_woken() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let scratch = super::super::files::Scratch::new("supervise-rung-wait");
        let run = scratch.run_dir();
        let store = super::super::stop::store_beside(&run).unwrap();
        if mdkg_api::wake::Waiter::arm_for(&store, Some("alice")).polls() {
            // No doorbell here (a sandbox): such a wait asks every 200 ms.
            return;
        }
        let asked = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let check = || {
            asked.fetch_add(1, Ordering::SeqCst);
            stop.load(Ordering::SeqCst)
        };
        let until = std::time::Instant::now() + Duration::from_secs(1);
        assert!(!rung_wait(&store, Some("alice"), until, None, &check));
        assert!(asked.load(Ordering::SeqCst) <= 2, "{asked:?}");

        // Set, then rung: the wait ends well before its deadline.
        let started = std::time::Instant::now();
        let stopped = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::SeqCst);
                super::super::stop::ring(&run, ["alice"]);
            });
            rung_wait(
                &store,
                Some("alice"),
                started + Duration::from_secs(20),
                None,
                &check,
            )
        });
        assert!(stopped);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// Every in-process stop rings: a pause of a control that rings ends
    /// at a request from another thread, and at a failure, at once.
    #[test]
    fn a_ringing_controls_pause_ends_at_its_stop() {
        let scratch = super::super::files::Scratch::new("supervise-rung-pause");
        let run = scratch.run_dir();
        let store = super::super::stop::store_beside(&run).unwrap();
        if mdkg_api::wake::Waiter::arm_for(&store, None).polls() {
            return;
        }
        for fail in [false, true] {
            let control = Control::default();
            control.rings(&run, &["alice".to_owned()], None);
            let started = std::time::Instant::now();
            std::thread::scope(|s| {
                s.spawn(|| {
                    with_control(Some(&control), || pause(Duration::from_secs(600)));
                });
                std::thread::sleep(Duration::from_millis(200));
                if fail {
                    control.fail(RunError::failure("run.agent_failed", "a test"));
                } else {
                    control.request_stop();
                }
            });
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{fail}: {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn bounded_test_rejects_a_filter_that_runs_no_tests() {
        let error = std::panic::catch_unwind(|| {
            bounded_test("supervise::control::tests::missing_watchdog_test", || {
                panic!("a nonexistent test cannot run this closure");
            });
        })
        .expect_err("a successful child with zero tests must be refused");
        let message = error
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| error.downcast_ref::<&str>().copied())
            .unwrap_or_default();
        assert!(
            message.contains("did not pass exactly one test"),
            "{message}"
        );
    }

    #[test]
    fn fatal_error_survives_normal_stop_and_later_failures() {
        let c = Control::default();
        c.request_stop();
        let first = RunError::failure("run.io_failed", "durable completion failed");
        c.fail(first.clone());
        c.fail(RunError::failure("run.agent_failed", "later panic"));
        c.request_stop();
        assert!(c.stopped());
        assert_eq!(c.failure(), Some(first.clone()));
        assert_eq!(c.clone().failure(), Some(first));
    }

    #[test]
    fn control_is_scoped_per_thread_and_restored_after_unwind() {
        assert_eq!(wait_secs(600), 600);
        let c = Control::default();
        c.request_stop();
        let _ = std::panic::catch_unwind(|| {
            with_control(Some(&c), || {
                assert!(stop_requested());
                assert_eq!(wait_secs(600), 600);
                assert_eq!(wait_secs(1), 30);
                assert_eq!(wait_secs(0), 30);
                assert!(!std::thread::spawn(stop_requested).join().expect("child"));
                panic!("restore test");
            })
        });
        assert!(!stop_requested());
        assert_eq!(wait_secs(600), 600);
    }

    /// The room-supervisor lease is renewed before each turn is admitted:
    /// a renewal admits it, a busy store keeps it waiting, and a lease
    /// another holder took stops the supervisor with that error, so it
    /// drains and fails rather than drive the room beside them; every
    /// worker's next stop check then stops too.
    #[test]
    fn each_admission_renews_the_room_lease_and_a_lost_one_stops_the_supervisor() {
        let renewals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let answer = Arc::new(Mutex::new(Ok::<(), RunError>(())));
        let (counted, answered) = (renewals.clone(), answer.clone());
        super::super::room::hold(Arc::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            answered.lock().unwrap().clone()
        }));
        let c = Control::default();
        let other = Control::default();
        with_control(Some(&c), || {
            assert!(matches!(admit_turn(), Admit::Yes));
            *answer.lock().unwrap() = Err(RunError::failure("coord.store_failed", "busy"));
            assert!(matches!(admit_turn(), Admit::Unreadable(e) if e.code == "coord.store_failed"));
            assert!(!c.stopped());
            *answer.lock().unwrap() = Err(RunError::new(
                mdkg_session::error::ErrorKind::Conflict,
                "coord.lease_held",
                "taken",
            ));
            assert!(matches!(admit_turn(), Admit::Stop));
        });
        with_control(Some(&other), || assert!(stop_requested()));
        super::super::room::let_go();
        assert_eq!(renewals.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(c.stopped());
        assert_eq!(c.failure().map(|e| e.code), Some("coord.lease_held".into()));
        assert_eq!(
            other.failure().map(|e| e.code),
            Some("coord.lease_held".into())
        );
    }

    #[test]
    fn stopping_wakes_backoff_and_keeps_restart_progress() {
        let c = backoff_case(false);
        let next = Control::from_progress(c.progress());
        with_control(Some(&next), || {
            assert!(!stop_requested());
            assert_eq!(
                load_progress("worker"),
                Progress {
                    ran: 2,
                    seen: Some(17),
                    check_inbox: false
                }
            );
        });
    }

    fn backoff_case(fail_readiness: bool) -> Control {
        let c = Control::default();
        std::thread::scope(|s| {
            let _stop = StopOnDrop(c.clone());
            let (ready, waiting) = std::sync::mpsc::channel();
            let worker_control = c.clone();
            s.spawn(move || {
                with_control(Some(&worker_control), || {
                    save_progress(
                        "worker",
                        Progress {
                            ran: 2,
                            seen: Some(17),
                            check_inbox: false,
                        },
                    );
                    ready.send(()).expect("ready");
                    pause(Duration::from_secs(600));
                    assert!(stop_requested());
                })
            });
            waiting.recv_timeout(STARTUP).expect("waiting");
            if fail_readiness {
                force_readiness_timeout();
            }
            c.request_stop();
        });
        c
    }

    #[test]
    fn backoff_readiness_timeout_stops_before_joining() {
        bounded_timeout_test(
            "supervise::control::tests::backoff_readiness_timeout_stops_before_joining",
            || {
                backoff_case(true);
            },
        );
    }
}
