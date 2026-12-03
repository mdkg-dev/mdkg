//! `agents up`: the supervisor's lifecycle, a long-running process rather
//! than a request (the registry lists it outside the operation table). It
//! takes the room's lease, prepares the selected agents (`ready`), runs
//! a manual `--once` pass or the watch ([`crate::supervise::up_durable`]),
//! and decides how it ends: drained, stopped by SIGTERM, restarted by a
//! re-exec, or failed. The interface that runs it parses the arguments,
//! catches the signal and writes what it shows ([`Show`]); every
//! preparation, supervision, reload and termination decision is here.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use mdkg_api::GraphError;
use mdkg_api::agents::run_error;
use mdkg_format::Code;
use mdkg_session::digest::terminal_safe;

use crate::host::Host;
use crate::supervise::{self, Event, Guard, Up, registry::ExitReason};
use crate::{receiver, state};

mod ready;
mod room;

use ready::{Ready, check_up_arguments, ready, warn_sync_record};

/// What `agents up` runs: its command line's options, parsed.
#[derive(Debug, Clone, Default)]
pub struct UpRequest {
    /// The agents to run (default: configured agents, else saved agents,
    /// plus interactive registrations without a headless spec).
    pub agents: Vec<String>,
    /// Run what's waiting now, then stop.
    pub once: bool,
    /// Stop each agent after this many turns.
    pub max_turns: Option<u64>,
    /// End each idle wait after this many seconds and wait again.
    pub wait: Option<u64>,
    /// Each agent's first turn starts a new session.
    pub fresh: bool,
    /// Instructions for a manual pass.
    pub prompt: Option<String>,
    /// The reply kind for a manual pass.
    pub reply_kind: Option<String>,
    /// Override the most messages shown in each turn.
    pub limit: Option<i64>,
    /// Override the turn timeout in seconds.
    pub timeout: Option<u64>,
    /// Keep each turn's logs after importing its reply.
    pub keep_logs: bool,
    /// Print the planned command and prompt.
    pub dry_run: bool,
    /// The mdkg binary the agents' MCP servers run.
    pub binary: Option<PathBuf>,
    /// OpenCode only: allow its Zen models.
    pub allow_zen: bool,
    /// Print one JSON envelope per event, a line each.
    pub json: bool,
}

impl UpRequest {
    /// The options this pass sets on every agent it runs
    /// ([`crate::watch::run_args`]).
    fn pass(&self) -> crate::watch::PassArgs {
        crate::watch::PassArgs {
            fresh: self.fresh,
            binary: self.binary.clone(),
            prompt: self.prompt.clone(),
            reply_kind: self.reply_kind.clone(),
            limit: self.limit,
            timeout: self.timeout,
            keep_logs: self.keep_logs,
            dry_run: self.dry_run,
            allow_zen: self.allow_zen,
        }
    }
}

/// What `agents up` shows, written by the interface that runs it.
pub trait Show: Sync {
    /// One lifecycle event: an agent's turn, wake, pause or stop.
    fn event(&self, agent: &str, event: &Event<'_>);
    /// A line on standard output.
    fn out(&self, line: &str);
    /// A line on standard error: a warning or a note.
    fn err(&self, line: &str);
    /// `agents up` refused or failed: shown as the interface shows a
    /// failure, and the exit code it ends with.
    fn failed(&self, error: GraphError) -> u8;
}

/// The graph sync the interface runs beside the watch, after its first
/// pull (G13, answer (b)).
pub trait GraphSync: Send {
    /// Its timers, until `drained` disconnects (every turn drained).
    fn run(self: Box<Self>, top: &Path, drained: &std::sync::mpsc::Receiver<()>);
}

/// The interface's part of `agents up`: its calls, its process inputs and
/// what it shows.
pub struct Interface<'a> {
    /// The interface's calls ([`Host`]): the repository, the actor, the
    /// lease inputs and the graph-ref binding.
    pub host: Host,
    /// The caller, as graph sync's outside-a-turn check reads it.
    pub caller: &'a mdkg_api::Caller,
    /// The build this process runs, recorded on the supervisor.
    pub build: mdkg_session::builds::Build,
    /// The store doorbell's safety poll, when the machine sets one.
    pub wake_safety_poll: Option<Duration>,
    /// Registers this process's build for the agents it runs, until the
    /// handle drops.
    pub hold_process: &'a dyn Fn(Vec<String>) -> Option<crate::builds::Held>,
    /// Starts the graph sync with its first pull, for a graph ref with
    /// timers; it runs beside the watch.
    pub graph_sync: &'a dyn Fn(&Path, &mdkg_api::graph_sync::GraphRef) -> Box<dyn GraphSync>,
    /// Set once SIGTERM arrives.
    pub term: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The watcher's socket, which SIGTERM's handler rings, if it was made.
    pub bell: Option<&'a TermBell>,
    /// Where it shows its lines and events: for the life of the process,
    /// since the supervisor's counts thread warns through it too.
    pub show: &'static dyn Show,
}

impl std::fmt::Debug for Interface<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interface")
            .field("build", &self.build)
            .field("wake_safety_poll", &self.wake_safety_poll)
            .field("bell", &self.bell)
            .finish_non_exhaustive()
    }
}

/// The watcher's socket: SIGTERM's handler and every stop of the control
/// ([`supervise::Control::rings`]) send a byte to `ring`; the watcher
/// blocks on `wait`.
#[derive(Debug)]
pub struct TermBell {
    wait: std::os::unix::net::UnixDatagram,
    ring: std::sync::Arc<std::os::unix::net::UnixDatagram>,
}

impl TermBell {
    /// The two ends of a datagram pair: the one the watcher waits on, and
    /// the one rings are sent to.
    pub fn new(
        wait: std::os::unix::net::UnixDatagram,
        ring: std::sync::Arc<std::os::unix::net::UnixDatagram>,
    ) -> Self {
        Self { wait, ring }
    }

    /// Blocks until a ring or `until` (with none, until a ring), taking
    /// every ring queued.
    fn wait_until(&self, until: Option<std::time::Instant>) {
        let timeout = match until {
            Some(until) => {
                let left = until.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return;
                }
                Some(left)
            }
            None => None,
        };
        if self.wait.set_read_timeout(timeout).is_err() {
            return;
        }
        let mut byte = [0u8; 1];
        if self.wait.recv(&mut byte).is_ok() {
            let _ = self.wait.set_nonblocking(true);
            while self.wait.recv(&mut byte).is_ok() {}
            let _ = self.wait.set_nonblocking(false);
        }
    }
}

/// Runs `agents up` for the agents `a` selects, at `root`, as `actor`, and
/// returns its exit code. What it shows goes to `iface.show`.
pub fn up(root: &Path, actor: Option<String>, a: &UpRequest, iface: &Interface<'_>) -> u8 {
    let show = iface.show;
    // First, so an install while this starts up still restarts it.
    let binary = supervise::reload::binary_at_start();
    // The arguments first: checking them reads nothing, not even the
    // repository. Then the room's lease, before anything that syncs,
    // prepares, replays or publishes (P3LEASE): a re-exec renews the one it
    // inherited, and every return releases it. A manual pass takes it too;
    // only a dry run doesn't. A re-exec takes it before its checks, so one
    // that exits early still releases the lease it inherited.
    let token = supervise::reload::ExecToken::inherited().filter(|_| !a.dry_run);
    let supervisor_id = (token.as_ref())
        .and_then(|_| supervise::registry::inherited())
        .map_or_else(|| uuid::Uuid::now_v7().to_string(), |(id, _)| id);
    let checked = if token.is_some() {
        Ok(())
    } else {
        check_up_arguments(a)
    };
    let room = match checked.map_err(|(e, _)| e).and_then(|()| {
        (!a.dry_run)
            .then(|| room::RoomLease::take(&iface.host, show, root, &supervisor_id))
            .transpose()
    }) {
        Ok(room) => room,
        Err(e) => {
            if let Some(token) = &token {
                finish_handed_off(iface, root, token, &[], Some(e.diagnostic.code.as_str()));
            }
            return failed(iface, e);
        }
    };
    if token.is_some()
        && let Err((e, finish)) = check_up_arguments(a)
    {
        if let (Some(token), true) = (&token, finish) {
            finish_handed_off(iface, root, token, &[], None);
        }
        return failed(iface, e);
    }
    // G13 (answer (b)): graph sync's timers, in ref mode, with or without
    // a remote yet (one configured while `up` runs is picked up, Terra
    // #18984). The first pull runs here, before `ready` reads the
    // definitions and policies turns are prepared from. No network sync
    // starts inside an agent's turn (DECISION 19 (T1)): the syncer starts
    // only after the outside-turn check `graph sync` and `graph remote
    // approve` make; inside one, `up` runs without sync and says so once.
    let sync_graph = (!a.once)
        .then(|| (iface.host.open)(root).ok())
        .flatten()
        .and_then(|repo| {
            mdkg_graph::graphref::resolve(&repo.top)
                .ok()
                .flatten()
                .map(|g| (repo.place.top, g))
        })
        .filter(|(top, graph)| {
            match mdkg_api::graph_sync::outside_turn(top, graph, "graph.sync_in_turn", iface.caller)
            {
                Ok(()) => true,
                Err(e) => {
                    show.err(&format!(
                        "agents up: graph sync is off for this run: {}",
                        terminal_safe(&e.to_string())
                    ));
                    false
                }
            }
        });
    let syncer = sync_graph
        .as_ref()
        .map(|(top, graph)| (iface.graph_sync)(top, graph));
    let Ready {
        dir,
        agents,
        mails,
        mut progress,
        definitions,
        store,
        sync_waited,
    } = match ready(iface, root, actor, a, &supervisor_id) {
        Ok(r) => r,
        Err(e) => {
            if let Some(token) = &token {
                finish_handed_off(iface, root, token, &[], Some(e.diagnostic.code.as_str()));
            }
            return failed(iface, e);
        }
    };
    if let Some(token) = &token {
        let selected: Vec<String> = agents.iter().map(|s| s.name.clone()).collect();
        finish_handed_off(iface, root, token, &selected, None);
    }
    let _process_build = if a.dry_run {
        None
    } else {
        (iface.hold_process)(agents.iter().map(|a| a.name.clone()).collect())
    };
    let (supervisor, held) = if a.dry_run {
        (None, std::collections::BTreeSet::new())
    } else {
        match room::start(
            show,
            &iface.build,
            room.as_ref(),
            &supervisor_id,
            &dir,
            &agents,
        ) {
            Ok(registered) => registered,
            Err(e) => {
                // A start refused here admitted nothing: no watch it began
                // is left to refuse a later, different invocation.
                progress.iter_mut().for_each(|saved| drop(saved.finish()));
                return failed(iface, e);
            }
        }
    };
    // Moved after the supervisor, so it's released once every turn has
    // joined and before the record's `stopped` event: whoever sees that
    // event finds the room free.
    let _room = room;
    if let (Some(supervisor), Some(waited)) = (&supervisor, sync_waited) {
        warn_sync_record(show, supervisor.note_sync_waited(waited.as_secs()));
        let secs = waited.as_secs().to_string();
        supervise::events::warn(supervise::events::record(
            supervisor.run_dir(),
            &supervisor.id(),
            supervise::events::Kind::SyncWaited,
            supervise::events::Note {
                reason: Some(&secs),
                ..supervise::events::Note::default()
            },
        ));
    }
    // Declared after the supervisor, so it stops before the record is
    // removed.
    let _counts = CountsRefresh::start(iface, supervisor.clone(), store.as_deref());
    // Explicit names with --once are a manual pass. Default discovery still
    // uses the automatic policy, guard and interactive receiver paths.
    if a.once && !a.agents.is_empty() {
        let mut exit = 0;
        for (index, (agent, mut mail)) in agents.iter().zip(mails).enumerate() {
            // Explicit --once is one manual pass even without a supplied
            // budget. A crash after completion but before finish must not
            // repeat a model turn or dispatch newer mail in this same pass.
            if !a.dry_run && progress[index].record().is_some_and(|r| r.progress.ran > 0) {
                continue;
            }
            // A stop its dead supervisor left is honoured here too: the
            // pass skips the agent and the request is done with, as a
            // drain before any turn would leave it (DECISION 1).
            if held.contains(&agent.name) {
                if let Err(e) = supervise::stop::remove(&dir, &agent.name) {
                    show.err(&format!(
                        "warning: {}'s stop request: {}",
                        terminal_safe(&agent.name),
                        mdkg_api::shown::shown_path(&e.message)
                    ));
                }
                continue;
            }
            // Renewed before each turn of the pass, as a watch's admission does.
            if let Err(e) = supervise::room::renew() {
                record_exit(
                    show,
                    supervisor.as_deref(),
                    &progress,
                    ExitReason::Failed,
                    Some(&e.code),
                );
                return failed(iface, run_error(e));
            }
            if receiver::mode(
                agent.opts.graph_root.as_deref().unwrap_or(root),
                &dir,
                &agent.name,
            )
            .is_ok_and(|m| m == receiver::Mode::Interactive)
            {
                let how = Up {
                    once: true,
                    max_turns: a.max_turns,
                    wait_secs: a.wait.unwrap_or(supervise::NO_DEADLINE_SECS),
                    pause: Duration::from_secs(5),
                    fresh: a.fresh,
                };
                let result = receiver::supervise_durable(
                    &mut mail,
                    &dir,
                    agent,
                    &how,
                    &|name, event| show.event(name, &event),
                    &mut progress[index],
                );
                if let Err(e) = result {
                    once_faulted(supervisor.as_deref(), &agent.name, &e);
                    record_exit(
                        show,
                        supervisor.as_deref(),
                        &progress,
                        ExitReason::Failed,
                        Some(e.code.as_str()),
                    );
                    return failed(iface, run_error(e));
                }
                continue;
            }
            let mut fatal = false;
            // The capacity count carries across passes, as across a watch.
            let mut capacity = supervise::Capacity::load(&dir, &agent.name);
            let capacity_fresh = !a.dry_run && capacity.fresh_next();
            let mut opts = agent.opts.clone();
            // An operator's --fresh is a rotation; otherwise capacity
            // recovery names itself in the turn record.
            if capacity_fresh && !opts.flags.fresh {
                opts.fresh_reason = Some(crate::turn::session::CAPACITY);
            }
            opts.flags.fresh |= capacity_fresh;
            // The turn's number once it starts; none if it never did.
            let mut number = None;
            let turn_id = uuid::Uuid::now_v7().to_string();
            let result = (|| {
                let mut saved = match mdkg_session::state::load(&dir, &agent.name)? {
                    Some(saved) => saved,
                    None if a.dry_run => {
                        state::resolve(&agent.name, None, opts.flags.clone(), root)?
                    }
                    None => {
                        return Err(mdkg_session::RunError::usage(
                            "run.unknown_agent",
                            "no saved agent",
                        ));
                    }
                };
                // Readers count a turn as running only while its
                // supervisor's record says so (A7).
                number = Some(saved.turns.saturating_add(1));
                // The turn's id, minted here so its lifecycle start names
                // it; admission gives the turn this id.
                opts.turn_id = Some(turn_id.clone());
                opts.turn_indexed = Default::default();
                if let Some(s) = &supervisor {
                    let _ = s.set_for(
                        &agent.name,
                        supervise::registry::AgentState::Running,
                        number,
                        None,
                        Some(&turn_id),
                    );
                }
                let report = if a.dry_run {
                    crate::turn::turn(&mut mail, &dir, &mut saved, &opts)?
                } else {
                    let watch = supervise::TurnWatch::new(&mut progress[index], None)
                        .inspect_err(|_| fatal = true)?;
                    match crate::turn::turn_watched(&mut mail, &dir, &mut saved, &opts, watch)
                        .inspect_err(|_| fatal = true)?
                    {
                        supervise::WatchedOutcome::Unclaimed(error) => return Err(error),
                        supervise::WatchedOutcome::Completed { result, .. } => (*result)?,
                    }
                };
                if !a.dry_run
                    && let Some(thread) = &report.thread
                {
                    Guard::update(&dir, &agent.name, true, |guard| {
                        guard.clear(Some(thread));
                        Ok(())
                    })?;
                }
                Ok(report)
            })();
            if let Some(s) = &supervisor {
                if let Some(number) = number {
                    let (kind, note) = supervise::events::turn_end_note(
                        &result,
                        number,
                        opts.turn_indexed
                            .load(std::sync::atomic::Ordering::SeqCst)
                            .then_some(turn_id.as_str()),
                    );
                    s.event_note(kind, &agent.name, note);
                }
                let _ = s.set(&agent.name, supervise::registry::AgentState::Idle);
            }
            if fatal {
                let e = result.expect_err("fatal turn bridge");
                once_faulted(supervisor.as_deref(), &agent.name, &e);
                record_exit(
                    show,
                    supervisor.as_deref(),
                    &progress,
                    ExitReason::Failed,
                    Some(e.code.as_str()),
                );
                return failed(iface, run_error(e));
            }
            if !a.dry_run {
                capacity.after(&result, capacity_fresh);
                if let Err(e) = capacity.save(&dir, &agent.name) {
                    show.err(&format!("warning: {}", terminal_safe(&e.message)));
                }
            }
            if let Err(error) = &result {
                exit = run_error(error.clone()).kind.exit_code();
            }
            show.event(&agent.name, &Event::Turn(&result));
        }
        if !a.dry_run
            && let Some(e) = progress.iter_mut().find_map(|saved| saved.finish().err())
        {
            record_exit(
                show,
                supervisor.as_deref(),
                &progress,
                ExitReason::Failed,
                Some(e.code.as_str()),
            );
            return failed(iface, run_error(e));
        }
        // The pass ran; a turn that failed is its own last_turn.
        record_exit(
            show,
            supervisor.as_deref(),
            &progress,
            ExitReason::Once,
            None,
        );
        return exit;
    }
    // Each agent's thread takes its own mail client, by its name.
    let names: Vec<String> = agents.iter().map(|s| s.name.clone()).collect();
    let mails = Mutex::new(
        names
            .iter()
            .cloned()
            .zip(mails.into_iter().map(Some))
            .collect::<Vec<_>>(),
    );
    let make = |name: &str| {
        let mut m = mails.lock().unwrap_or_else(|e| e.into_inner());
        m.iter_mut()
            .find(|(n, _)| n == name)
            .and_then(|(_, c)| c.take())
            .expect("one mail client per agent")
    };
    let printing = Mutex::new(());
    let json = a.json;
    let on = |agent: &str, ev: Event<'_>| {
        let _held = printing.lock().unwrap_or_else(|e| e.into_inner());
        show.event(agent, &ev);
    };
    let how = Up {
        wait_secs: a.wait.unwrap_or(supervise::NO_DEADLINE_SECS),
        max_turns: a.max_turns,
        once: a.once,
        pause: Duration::from_secs(5),
        fresh: a.fresh,
    };
    if !json {
        show.out(&format!("agents up: {}", names.join(", ")));
    }
    let control = supervise::Control::default().with_wake_safety_poll(iface.wake_safety_poll);
    if let Some(supervisor) = &supervisor {
        control.set_supervisor(supervisor.clone());
    }
    // Every stop rings: the store's doorbell, which the workers' waits
    // block on, and the watcher's socket (a long-running watch's), which
    // SIGTERM's handler rings too. A wait then blocks until a ring.
    let bell = iface.bell.filter(|_| !a.once);
    control.rings(&dir, &names, bell.map(|b| b.ring.clone()));
    // A long-running watch restarts when a definition it runs on changes,
    // its binary is replaced or a newer build moves the store, and stops on
    // SIGTERM: workers finish their turns first (below). A second SIGTERM
    // takes the default action, at once.
    // Registered by the interface before anything ran (the CLI's main), so a
    // SIGTERM during startup's git (a worker's `git worktree add`) waits
    // for it instead of killing mdkg under it.
    let term = iface.term.clone();
    let watch = (!a.once)
        .then(|| std::sync::Arc::new(supervise::reload::Watch::new(definitions, binary, store)));
    // Read again before each turn is admitted, so a turn never starts
    // from a definition edited since the last poll.
    if let Some(watch) = &watch {
        control.restart_on(watch.clone());
    }
    let stop = Mutex::new(None::<Stop>);
    // The control reads the SIGTERM flag itself: once the handler has run,
    // no worker is admitted to another turn, with no watcher tick between
    // (decision 01a1a7dc). The exit below reads the flag again for
    // Stop::Term.
    if !a.once {
        control.stop_on(term.clone());
    }
    let result = std::thread::scope(|s| {
        // Dropped once every turn has drained, which ends the graph sync's
        // sleep at once; on an unwind too, so the scope never waits on it.
        let (drained, drained_seen) = std::sync::mpsc::channel::<()>();
        let watcher = watch.as_ref().map(|watch| {
            s.spawn(|| {
                let every = reload_look();
                if let Some(every) = every {
                    RELOAD_WAKE.every(every);
                }
                let mut look = every.map(|every| std::time::Instant::now() + every);
                loop {
                    // The SIGTERM flag first: control already reads it, so
                    // `stopped()` turns true with it, and the stop it asked
                    // for is named here before the loop ends.
                    let why = if term.load(std::sync::atomic::Ordering::SeqCst) {
                        Some(Stop::Term)
                    } else if control.stopped() {
                        break;
                    } else if look.is_some_and(|look| std::time::Instant::now() >= look) {
                        RELOAD_WAKE.woke();
                        look = every.map(|every| std::time::Instant::now() + every);
                        watch.changed().map(Stop::Restart)
                    } else {
                        // Until SIGTERM or a stop rings, or the next look
                        // when the machine sets one.
                        match &bell {
                            Some(bell) => bell.wait_until(look),
                            None => {
                                RELOAD_TICK_WAKE.every(RELOAD_TICK);
                                RELOAD_TICK_WAKE.woke();
                                std::thread::sleep(RELOAD_TICK);
                            }
                        }
                        None
                    };
                    if let Some(why) = why {
                        if !json {
                            show.err(&format!("agents up: {why}; finishing turns first"));
                        }
                        // Readers see the drain when it begins, not when
                        // the last turn has finished; once, if the check
                        // before a turn found a restart first.
                        control.note_draining(match why {
                            Stop::Term => "signal",
                            Stop::Restart(_) => "restart",
                        });
                        *stop.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
                        control.request_stop();
                        break;
                    }
                }
            })
        });
        // G13 (answer (b)): graph sync's pull and push timers, with a graph
        // remote in ref mode only; they push only to an approved, unchanged
        // destination (the interface's [`GraphSync`]). The first pull finishes before
        // any turn is admitted, and the timers run until every turn has
        // drained (Terra #18237).
        let syncer = sync_graph
            .as_ref()
            .zip(syncer)
            .map(|((top, _), syncer)| s.spawn(move || syncer.run(top, &drained_seen)));
        let result =
            supervise::up_durable(&make, &dir, &agents, &how, &on, &control, &mut progress);
        drop(drained);
        control.request_stop();
        if let Some(watcher) = watcher {
            let _ = watcher.join();
        }
        if let Some(syncer) = syncer {
            let _ = syncer.join();
        }
        result
    });
    // A SIGTERM during a restart's drain wins: the watcher stopped polling
    // once it chose the restart, so the flag is read again here, and the
    // watch stops instead of re-execing.
    let stop = if term.load(std::sync::atomic::Ordering::SeqCst) {
        Some(Stop::Term)
    } else {
        stop.into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .or_else(|| control.restart().map(Stop::Restart))
    };
    let finish = |progress: &mut Vec<supervise::progress::Locked>| {
        for saved in progress {
            saved.finish().map_err(run_error)?;
        }
        Ok::<(), GraphError>(())
    };
    // Every agent drained by `agents stop`: done, whatever else was asked.
    let all_stopped = supervisor
        .as_ref()
        .is_some_and(|s| s.stopped().len() == agents.len());
    let exited = |progress: &[supervise::progress::Locked], reason, code| {
        record_exit(show, supervisor.as_deref(), progress, reason, code)
    };
    match result {
        Ok(_) if all_stopped => {
            if let Err(e) = finish(&mut progress) {
                exited(
                    &progress,
                    ExitReason::Failed,
                    Some(e.diagnostic.code.as_str()),
                );
                return failed(iface, e);
            }
            exited(&progress, ExitReason::Drained, None);
            if !json {
                show.err("agents up: every agent stopped by agents stop");
            }
            0
        }
        Ok(_) if stop == Some(Stop::Term) => {
            if let Err(e) = finish(&mut progress) {
                exited(
                    &progress,
                    ExitReason::Failed,
                    Some(e.diagnostic.code.as_str()),
                );
                return failed(iface, e);
            }
            exited(&progress, ExitReason::Signal, None);
            show.err("agents up: stopped by SIGTERM; turns finished");
            0
        }
        Ok(_) if let Some(Stop::Restart(why)) = &stop => {
            // A store that moved under this same binary fails again in a
            // re-exec: stop once, with what to do.
            if let supervise::reload::Reason::Store(_) = why
                && !watch.as_ref().is_some_and(|w| w.binary_replaced())
            {
                if let Err(e) = finish(&mut progress) {
                    exited(
                        &progress,
                        ExitReason::Failed,
                        Some(e.diagnostic.code.as_str()),
                    );
                    return failed(iface, e);
                }
                exited(&progress, ExitReason::Failed, Some("coord.store_failed"));
                return failed(
                    iface,
                    run_error(
                        mdkg_session::RunError::failure("coord.store_failed", why.to_string())
                            .with_hint(NEWER_STORE_HINT),
                    ),
                );
            }
            // Unfinished on purpose: the re-exec continues each watch.
            let token = supervise::reload::ExecToken {
                pid: std::process::id(),
                watches: progress
                    .iter()
                    .filter(|saved| !saved.released())
                    .filter_map(|saved| saved.record())
                    .map(|r| (r.agent.clone(), r.watch_id.clone()))
                    .collect(),
            };
            show.err(&format!(
                "agents up: {}; turns finished, restarting",
                terminal_safe(&why.to_string())
            ));
            // The progress locks close on exec, as every descriptor std
            // opens does; the build record goes first, since its Drop won't run.
            drop(_process_build);
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let error = match supervise::reload::invocation_path() {
                Ok(program) => {
                    // The re-exec keeps this supervisor's id, and leaves out
                    // the agents it stopped.
                    let mut env: Vec<(&str, String)> = supervisor
                        .iter()
                        .map(|s| {
                            (
                                supervise::registry::ENV,
                                supervise::registry::handoff(&s.id(), &s.stopped()),
                            )
                        })
                        .collect();
                    env.push((
                        supervise::reload::CAUSE_ENV,
                        supervise::reload::Restart::of(why).as_str().into(),
                    ));
                    supervise::reload::exec(&program, &token, &env)
                }
                Err(e) => e,
            };
            // One clear stop, never a retry: a broken install fails the same
            // way again. Finished, so starting it by hand needs no resume.
            if let Err(e) = finish(&mut progress) {
                exited(
                    &progress,
                    ExitReason::Failed,
                    Some(e.diagnostic.code.as_str()),
                );
                return failed(iface, e);
            }
            exited(
                &progress,
                ExitReason::Failed,
                Some(mdkg_session::error::CODE_IO),
            );
            failed(
                iface,
                run_error(mdkg_session::RunError::io(
                    "can't restart agents up; start it again",
                    error,
                )),
            )
        }
        Ok(ran) => {
            if let Some(e) = progress.iter_mut().find_map(|saved| saved.finish().err()) {
                exited(&progress, ExitReason::Failed, Some(e.code.as_str()));
                return failed(iface, run_error(e));
            }
            // Each agent's own end, as its worker noted it (#20977). One
            // that noted none ended a --once pass, or isn't recorded: its
            // reason is never guessed. A drained agent was recorded as it
            // was let go, and its released lock writes nothing here.
            for (agent, held) in agents.iter().zip(&progress) {
                let (reason, code) = match control.ended(&agent.name) {
                    Some(supervise::End::Manual) => (ExitReason::Manual, None),
                    Some(supervise::End::Cap) => (ExitReason::Cap, None),
                    Some(supervise::End::ModeChanged) => (ExitReason::ModeChanged, None),
                    Some(supervise::End::UnknownAgent) => (
                        ExitReason::Failed,
                        Some(mdkg_session::error::CODE_UNKNOWN_AGENT),
                    ),
                    None if a.once => (ExitReason::Once, None),
                    None => continue,
                };
                record_exit(
                    show,
                    supervisor.as_deref(),
                    std::slice::from_ref(held),
                    reason,
                    code,
                );
            }
            if !json {
                let total: u64 = ran.iter().sum();
                show.out(&format!("{total} turn(s)"));
            }
            0
        }
        Err(e) => {
            exited(&progress, ExitReason::Failed, Some(e.code.as_str()));
            failed(iface, run_error(e))
        }
    }
}

/// A manual `--once` pass's fatal turn as a lifecycle event, as a watch's
/// worker records its own failure: `faulted` with the error's code.
fn once_faulted(
    supervisor: Option<&supervise::registry::Registered>,
    agent: &str,
    error: &mdkg_session::RunError,
) {
    if let Some(s) = supervisor {
        s.event(
            supervise::events::Kind::Faulted,
            agent,
            None,
            Some(&error.code),
        );
    }
}

/// Records why this `agents up` ended, kept per agent once its process is
/// gone (#20587). A failure to record it is a warning.
fn record_exit(
    show: &dyn Show,
    supervisor: Option<&supervise::registry::Registered>,
    progress: &[supervise::progress::Locked],
    reason: ExitReason,
    code: Option<&str>,
) {
    let Some(s) = supervisor else { return };
    let code = exit_code(code);
    for held in progress {
        if let Err(e) = supervise::registry::record_exit(s.run_dir(), &s.id(), held, reason, code) {
            exit_warning(show, &e);
        }
    }
}

fn exit_warning(show: &dyn Show, e: &mdkg_session::RunError) {
    show.err(&format!(
        "warning: can't record why agents up exited: {}",
        terminal_safe(&e.message)
    ));
}

/// A re-exec finishes each watch it was handed but won't continue, as a
/// clean stop would: one it couldn't start (a committed definition it
/// refuses) or one the reloaded config no longer selects. Its predecessor
/// drained it, so nothing is in flight, and starting it again then needs no
/// `agents resume`. `keep` are the watches this process continues. One
/// that's busy, unresolved or not the one handed over is left as it is.
///
/// `failed` is the code of a re-exec that couldn't start: each watch it
/// finishes here gets a `failed` exit with that code, written under that
/// watch's progress lock and the supervisor id the re-exec inherited
/// (#20977). One that's busy (another process holds it) gets none.
fn finish_handed_off(
    iface: &Interface<'_>,
    root: &Path,
    token: &supervise::reload::ExecToken,
    keep: &[String],
    failed: Option<&str>,
) {
    let show = iface.show;
    let Ok(repo) = (iface.host.open)(root) else {
        return;
    };
    let (Ok(graph), Ok(dir)) = (
        mdkg_api::agents::graph_id(&repo.root, &repo.top),
        mdkg_session::state::run_dir(&repo.top),
    ) else {
        return;
    };
    for (agent, watch) in &token.watches {
        if keep.contains(agent) {
            continue;
        }
        let Ok(mut saved) = supervise::progress::Locked::open(&dir, graph, agent) else {
            continue;
        };
        if !saved
            .record()
            .is_some_and(|r| !r.finished && !r.resume_pending && r.watch_id == *watch)
        {
            continue;
        }
        if let Err(e) = saved.finish() {
            show.err(&format!(
                "warning: {agent}'s watch is left unfinished: {}",
                terminal_safe(&e.message)
            ));
            continue;
        }
        if let Some(code) = failed
            && let Some((id, _)) = supervise::registry::inherited()
            && let Err(e) =
                supervise::registry::record_exit(&dir, &id, &saved, ExitReason::Failed, Some(code))
        {
            exit_warning(show, &e);
        }
    }
}

/// How often a long-running watch checks for SIGTERM when its socket
/// can't be made ([`TermBell`]); with one, a SIGTERM or a stop rings it.
const RELOAD_TICK: Duration = Duration::from_millis(250);
/// The SIGTERM fallback's timer, in the supervisor's counts: only when the
/// watcher's socket couldn't be made.
static RELOAD_TICK_WAKE: supervise::registry::TimedWake = supervise::registry::TimedWake::new(
    "reload_tick",
    "looks for a SIGTERM, since the watcher's socket couldn't be made",
);
/// The reload watch's timer, in the supervisor's counts: only on a machine
/// that sets one ([`reload_look`]).
static RELOAD_WAKE: supervise::registry::TimedWake = supervise::registry::TimedWake::new(
    "reload_look",
    "looks for a replaced binary, a store a newer build moved, or a changed definition, only \
     when the machine sets MDKG_RELOAD_LOOK_MS",
);

/// Writes the supervisor record's counts when asked, from registration
/// until `agents up` returns: through a manual `--once` pass, a watch, and
/// a stop's or restart's drain. Its thread blocks on the store's doorbell,
/// armed for the supervisor's counts mailbox
/// ([`supervise::registry::counts_mailbox`]): a reader's
/// [`supervise::registry::ask_counts`] rings it, and so does any commit
/// that rings every waiter. No timer, no spawn and no store read: an idle
/// supervisor's record is left as it was, its counts unchanged since.
/// Dropping the guard nudges and joins it.
struct CountsRefresh {
    done: Option<(
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        mdkg_api::wake::Nudge,
    )>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CountsRefresh {
    fn start(
        iface: &Interface<'_>,
        supervisor: Option<std::sync::Arc<supervise::registry::Registered>>,
        store: Option<&Path>,
    ) -> Self {
        let (Some(registered), Some(store)) = (supervisor, store) else {
            return Self {
                done: None,
                thread: None,
            };
        };
        let mailbox = supervise::registry::counts_mailbox(&registered.id());
        let mut waiter = mdkg_api::wake::Waiter::arm_for(store, Some(&mailbox))
            .with_safety_poll(iface.wake_safety_poll)
            .uncounted();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nudge = waiter.nudge();
        let ended = done.clone();
        let show = iface.show;
        let thread = std::thread::spawn(move || {
            let ended = || ended.load(std::sync::atomic::Ordering::SeqCst);
            loop {
                let far =
                    std::time::Instant::now() + Duration::from_secs(supervise::NO_DEADLINE_SECS);
                // On its doorbell the guard's nudge wakes it; a waiter that
                // polls asks the flag between its looks instead.
                let woke = if waiter.polls() {
                    waiter.wait(far, Some(&ended))
                } else {
                    waiter.wait(far, None)
                };
                if ended() || woke == mdkg_api::wake::Woke::Stopped {
                    return;
                }
                if let Err(e) = registered.refresh_counts() {
                    show.err(&format!("warning: {}", terminal_safe(&e.message)));
                }
            }
        });
        Self {
            done: Some((done, nudge)),
            thread: Some(thread),
        }
    }
}

impl Drop for CountsRefresh {
    fn drop(&mut self) {
        if let Some((done, nudge)) = self.done.take() {
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            nudge.send();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How often a long-running watch looks at its definitions, binary and
/// store when nothing rings: `$MDKG_RELOAD_LOOK_MS` (at least 100 ms), a
/// per-machine setting. Unset or `0`, it never looks on a timer: a
/// replaced binary, a store a newer build moved or a changed definition is
/// acted on before the next turn is admitted (the watch is read again
/// then), or by `agents restart`, and an idle supervisor takes no wake.
fn reload_look() -> Option<Duration> {
    std::env::var("MDKG_RELOAD_LOOK_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(|ms| Duration::from_millis(ms.max(100)))
}

/// Why a long-running watch drained.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stop {
    Term,
    Restart(supervise::reload::Reason),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Term => f.write_str("SIGTERM"),
            Self::Restart(why) => why.fmt(f),
        }
    }
}

/// A store a newer build moved stops `agents up` one way, whichever of
/// its parts saw it first: its watcher's `coord.store_failed`, with what to
/// do. A part that opens the store in process (a worker's lease calls, the
/// release of its turns) is refused with `coord.store_too_new` (DECISION 6,
/// 2026-11-12), which would otherwise make the stop's code depend on the
/// order. Any other refusal is its own.
fn newer_store_stop(e: GraphError) -> GraphError {
    if e.diagnostic.code != Code::CoordStoreTooNew {
        return e;
    }
    run_error(
        mdkg_session::RunError::failure("coord.store_failed", e.diagnostic.message.clone())
            .with_hint(NEWER_STORE_HINT),
    )
}

/// What a stop on a newer store says to do.
const NEWER_STORE_HINT: &str = "a newer mdkg upgraded the store; start agents up with that build";

/// [`newer_store_stop`]'s code for an exit record.
fn exit_code(code: Option<&str>) -> Option<&str> {
    match code {
        Some("coord.store_too_new") => Some("coord.store_failed"),
        other => other,
    }
}

/// `up` refused or failed: [`newer_store_stop`]'s one stop for a store a
/// newer build moved, then shown as the interface shows a failure.
fn failed(iface: &Interface<'_>, e: GraphError) -> u8 {
    iface.show.failed(newer_store_stop(e))
}

/// The store the checkout at `top` shares, opened as the interface opens
/// one, with its upgrade notices shown.
fn open_store(host: &Host, top: &Path) -> Result<mdkg_api::store::Store, GraphError> {
    let store = mdkg_api::store::open_for(top, (host.ttl_ms)())?;
    host.notify_upgrades(mdkg_api::store::upgrade_notices(&store));
    Ok(store)
}
