//! Receiver-owned queue dispatch. A launched process with an uncertain result
//! consumes its reservation; only a definite spawn failure can roll it back.
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Mode, invalid, reserve_payload_for, route, with_mode_on_renewal_failure};
use crate::harness::Adapted as _;
use crate::{
    identity,
    policy::Policy,
    state,
    supervise::{self, Event, Guard, Supervised, Up, progress},
};
use mdkg_api::hook::mail as hook_mail;
use mdkg_session::{RunError, mail::Mail, progress::Progress, progress::Receiver};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WakeStatus {
    Waiting,
    Busy,
    Suspended,
    Paused,
    NoMail,
    Queued,
    NotSent,
    DeliveryUnknown,
    ModeChanged,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Report {
    pub status: WakeStatus,
    pub session: Option<String>,
    pub through: Option<u64>,
}
impl Report {
    fn new(status: WakeStatus) -> Self {
        Self {
            status,
            session: None,
            through: None,
        }
    }
    fn launched(&self) -> bool {
        matches!(
            self.status,
            WakeStatus::Queued | WakeStatus::DeliveryUnknown
        )
    }
}

/// Dispatch accounting survives errors in route bookkeeping or lease release.
/// The supervisor must adopt this progress, never recount the public result.
#[must_use]
#[derive(Debug)]
pub struct WatchedDispatch {
    pub result: Result<Report, RunError>,
    pub progress: Progress,
}

// This borrow keeps the watch's progress lock held until after lease release.
// There is no drop-time completion: a panic or crash preserves the admission.
struct DispatchWatch<'a> {
    saved: &'a mut progress::Locked,
    before: Progress,
    admitted: Option<Receiver>,
    completed: Option<Progress>,
    failure: Option<RunError>,
}
impl<'a> DispatchWatch<'a> {
    fn new(saved: &'a mut progress::Locked, actor: &str) -> Result<Self, RunError> {
        saved.context_archive_path()?;
        let record = saved.record().ok_or_else(|| {
            RunError::failure("run.progress_invalid", "receiver progress has not started")
        })?;
        record.require_ready()?;
        if record.finished || record.agent != actor || record.progress.ran == u64::MAX {
            return Err(RunError::failure(
                "run.progress_invalid",
                "receiver progress is finished, exhausted, or names another actor",
            ));
        }
        let before = record.progress;
        Ok(Self {
            saved,
            before,
            admitted: None,
            completed: None,
            failure: None,
        })
    }

    fn fail<T>(&mut self, error: RunError) -> Result<T, RunError> {
        Err(self.failure.get_or_insert(error).clone())
    }

    fn check_admission(&mut self, admission: &Receiver) -> Result<(), RunError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if let Err(error) = self.saved.check_receiver_admission(admission) {
            return self.fail(error);
        }
        Ok(())
    }

    fn admit(&mut self, admission: Receiver) -> Result<(), RunError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if self.admitted.is_some() || self.completed.is_some() {
            return self.fail(RunError::failure(
                "run.progress_invalid",
                "receiver admitted twice",
            ));
        }
        if let Err(error) = self.saved.begin_receiver(admission.clone()) {
            return self.fail(error);
        }
        self.admitted = Some(admission);
        Ok(())
    }

    fn complete(&mut self, delivery: route::Delivery) -> Result<(), RunError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if self.completed.is_some() {
            return self.fail(RunError::failure(
                "run.progress_invalid",
                "receiver completed twice",
            ));
        }
        let Some(admission) = &self.admitted else {
            // Preparation and final ownership refusals cannot have spawned.
            if delivery == route::Delivery::NotSent {
                return Ok(());
            }
            return self.fail(RunError::failure(
                "run.progress_invalid",
                "receiver delivered without admission",
            ));
        };
        let next = Progress {
            ran: self.before.ran + u64::from(delivery != route::Delivery::NotSent),
            seen: self.before.seen,
            check_inbox: true,
        };
        if let Err(error) = self.saved.complete_receiver(admission, delivery, next) {
            return self.fail(error);
        }
        self.completed = Some(next);
        Ok(())
    }

    fn into_outcome(self, result: Result<Report, RunError>) -> Result<WatchedDispatch, RunError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.admitted.is_some() && self.completed.is_none()
            || self.admitted.is_none() && result.as_ref().is_ok_and(Report::launched)
        {
            return Err(RunError::failure(
                "run.progress_invalid",
                "receiver returned without durable completion",
            ));
        }
        Ok(WatchedDispatch {
            result,
            progress: self.completed.unwrap_or(self.before),
        })
    }
}

// Keep signal traps around the native absolute-clock guard. The shell owns
// the private group; killing only the native guard must also stop Codex,
// even while the receiver is stopped. No relative countdown starts here.
// Paths and mail are positional arguments, never shell source.
fn shell_guard() -> String {
    #[cfg(not(test))]
    let launch = "\"$@\" \"$$\" & child=$!";
    #[cfg(test)]
    let launch = "MDKG_QUEUE_GUARD_TEST_OWNER=$$ \"$@\" & child=$!";
    format!(
        r#"parent=$1; sleeper=$2; shift 2
stop() {{ trap '' INT TERM HUP; kill -s KILL -- "-$$" 2>/dev/null; exit 1; }}
trap stop INT TERM HUP
kill -0 "$parent" 2>/dev/null || exit 125
{launch}
while kill -0 "$child" 2>/dev/null; do
    kill -0 "$parent" 2>/dev/null || stop
    "$sleeper" 0.01 || stop
done
wait "$child"; result=$?
[ "$result" -eq 0 ] || [ "$result" -eq 125 ] || stop
exit "$result"
"#
    )
}

fn executable(program: &Path, cwd: &Path) -> Option<PathBuf> {
    executable_in(program, cwd, &std::env::var_os("PATH").unwrap_or_default())
}
fn executable_in(program: &Path, cwd: &Path, search_path: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let candidates = if program.components().count() > 1 || program.is_absolute() {
        vec![cwd.join(program)]
    } else {
        std::env::split_paths(search_path)
            .filter(|p| p.is_absolute())
            .map(|p| p.join(program))
            .collect()
    };
    candidates.into_iter().find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

// Executable discovery and command construction precede the last ownership
// check. The lease expiry and policy cap remain absolute across every spawn.
struct QueueCommand {
    command: Command,
    spec: super::guard::Spec,
}
struct QueueChild {
    process: Child,
    deadline: u64,
}
impl QueueCommand {
    fn prepare(
        program: &Path,
        cwd: &Path,
        session: &str,
        line: &str,
        timeout: Duration,
    ) -> Result<Self, route::Delivery> {
        let deadline = mdkg_format::time::now_ms()
            .saturating_add(timeout.min(Duration::from_secs(30)).as_millis() as u64);
        let program = executable(program, cwd).ok_or(route::Delivery::NotSent)?;
        let guard = std::env::current_exe().map_err(|_| route::Delivery::NotSent)?;
        let sleep =
            mdkg_session::bounded::find_system_tool("sleep").ok_or(route::Delivery::NotSent)?;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-p", "-c", &shell_guard(), "mdkg-queue-guard"])
            .arg(std::process::id().to_string())
            .arg(sleep)
            .arg(guard);
        #[cfg(not(test))]
        command.arg("__receiver-queue-guard");
        #[cfg(test)]
        command.args(["--exact", super::guard::TEST_ENTRY, "--nocapture"]);
        command
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        for name in crate::profile::NOT_INHERITED
            .iter()
            .copied()
            .chain([mdkg_ops::caller::TURN_MARK, mdkg_ops::caller::ACTOR_ENV])
        {
            command.env_remove(name);
        }
        for name in crate::auth::withheld_vars() {
            command.env_remove(name);
        }
        Ok(Self {
            command,
            spec: super::guard::Spec {
                deadline,
                program,
                session: session.into(),
                line: line.into(),
            },
        })
    }

    fn spawn_before(mut self, lease_deadline: u64) -> Result<QueueChild, route::Delivery> {
        self.spec.deadline = self.spec.deadline.min(lease_deadline);
        let spec = serde_json::to_string(&self.spec).map_err(|_| route::Delivery::NotSent)?;
        #[cfg(not(test))]
        self.command.arg(spec);
        #[cfg(test)]
        self.command.env(super::guard::TEST_SPEC, spec);
        if mdkg_format::time::now_ms() >= self.spec.deadline {
            return Err(route::Delivery::NotSent);
        }
        let process = self.command.spawn().map_err(|_| route::Delivery::NotSent)?;
        Ok(QueueChild {
            process,
            deadline: self.spec.deadline,
        })
    }
}

// Called only after the final route/lease checks, with those locks still held.
// An admission error is separate from proven non-delivery: its rename may
// already have succeeded, so the caller must retain the queue reservation.
fn spawn_watched(
    command: Result<QueueCommand, route::Delivery>,
    deadline: u64,
    watch: Option<&mut DispatchWatch<'_>>,
    admission: Receiver,
) -> Result<Result<QueueChild, route::Delivery>, RunError> {
    let command = match command {
        Ok(command) => command,
        Err(delivery) => return Ok(Err(delivery)),
    };
    if let Some(watch) = watch {
        watch.admit(admission)?;
    }
    Ok(command.spawn_before(deadline))
}

#[cfg(test)]
fn spawn_queue_before(
    program: &Path,
    cwd: &Path,
    session: &str,
    line: &str,
    timeout: Duration,
    deadline: u64,
) -> Result<QueueChild, route::Delivery> {
    QueueCommand::prepare(program, cwd, session, line, timeout)?.spawn_before(deadline)
}

fn wait_queue_held(
    child: QueueChild,
    renew: impl FnMut() -> Result<(), RunError>,
) -> route::Delivery {
    wait_queue_held_at(child, renew, mdkg_format::time::now_ms)
}

fn wait_queue_held_at(
    mut child: QueueChild,
    mut renew: impl FnMut() -> Result<(), RunError>,
    now: impl Fn() -> u64,
) -> route::Delivery {
    let mut renewed = Instant::now();
    loop {
        // Loss/outage after launch is ambiguous: kill the process group and
        // consume the reservation. Never restart a possibly delivered wake.
        let owns = now() < child.deadline
            && (renewed.elapsed() < Duration::from_millis(100) || {
                renewed = Instant::now();
                renew().is_ok()
            });
        match child.process.try_wait() {
            Ok(Some(status)) if status.code() == Some(super::guard::NOT_SENT.into()) => {
                // The guard reserves this exit code for never starting Codex.
                return route::Delivery::NotSent;
            }
            Ok(Some(status)) if owns && now() < child.deadline => {
                if status.success() {
                    return route::Delivery::Queued;
                }
                // A terminated outer guard can still have live descendants.
                stop_queue(&mut child);
                return route::Delivery::DeliveryUnknown;
            }
            Ok(None) if owns && now() < child.deadline => std::thread::sleep(super::guard::TICK),
            _ => {
                stop_queue(&mut child);
                return route::Delivery::DeliveryUnknown;
            }
        }
    }
}

fn stop_queue(child: &mut QueueChild) {
    if let Some(pid) = rustix::process::Pid::from_raw(child.process.id() as i32) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.process.kill();
    let _ = child.process.wait();
}

/// Reconcile under both locks, then check lock-free markers after all other
/// admission reads. This final check admits the spawn; a later observation
/// does not retract it. The callback must not wait for the child or call hooks.
#[cfg(test)]
fn spawn_current<T>(
    common: &Path,
    actor: &str,
    snapshot: &route::Route,
    spawn: impl FnOnce() -> T,
) -> Result<Result<T, WakeStatus>, RunError> {
    spawn_current_held(common, actor, snapshot, || Ok(u64::MAX), |_| spawn())
}

fn spawn_current_held<T>(
    common: &Path,
    actor: &str,
    snapshot: &route::Route,
    renew: impl FnOnce() -> Result<u64, RunError>,
    spawn: impl FnOnce(u64) -> T,
) -> Result<Result<T, WakeStatus>, RunError> {
    route::with_current(common, actor, |r| {
        if r.observation_pending || r.suspended {
            return Ok(Err(WakeStatus::Suspended));
        }
        if r.generation != snapshot.generation
            || r.session != snapshot.session
            || r.cwd != snapshot.cwd
        {
            return Ok(Err(WakeStatus::Waiting));
        }
        if r.working {
            return Ok(Err(WakeStatus::Busy));
        }
        let cwd = r
            .cwd
            .as_deref()
            .ok_or_else(|| invalid("receiver folder is missing"))?;
        if !mdkg_session::projection::Projections::read(cwd)?.hooks(mdkg_session::Harness::Codex) {
            return Ok(Err(WakeStatus::Waiting));
        }
        // Locks may have waited past expiry or a takeover. Renew without
        // reclaiming before the final marker/admission check.
        let deadline = renew()?;
        if super::evidence::pending(common, actor)? {
            return Ok(Err(WakeStatus::Suspended));
        }
        Ok(Ok(spawn(deadline)))
    })
}

/// One bounded admission and delivery attempt, wholly under the actor's run
/// lease. Header reads are no-mark. Final route validation and process creation
/// share the record lock; it is released before waiting, so hooks cannot deadlock.
pub(super) fn step(
    mail: &mut dyn Mail,
    root: &Path,
    common: &Path,
    dir: &Path,
    actor: &str,
    policy: &Policy,
    program: &Path,
) -> Result<Report, RunError> {
    step_inner(mail, (root, common, dir), actor, policy, program, None)
}

/// One dispatch with durable admission and completion. `saved` must already
/// be started and checkpointed with the caller's mail-wait cursor. All outer
/// errors are fatal: drain sibling workers and forbid re-exec. Inner errors
/// retain the ordinary receiver retry policy and the returned saved count.
/// This API does not start a supervisor or finish its watch.
pub fn dispatch_watched(
    mail: &mut dyn Mail,
    dir: &Path,
    agent: &Supervised,
    saved: &mut progress::Locked,
) -> Result<WatchedDispatch, RunError> {
    let root = agent
        .opts
        .graph_root
        .as_deref()
        .ok_or_else(|| invalid("receiver graph root is missing"))?;
    let common = agent
        .opts
        .common_dir
        .as_deref()
        .ok_or_else(|| invalid("receiver common directory is missing"))?;
    let program = agent
        .opts
        .program
        .clone()
        .unwrap_or_else(|| mdkg_session::Harness::Codex.program());
    let mut watch = DispatchWatch::new(saved, &agent.name)?;
    let result = step_inner(
        mail,
        (root, common, dir),
        &agent.name,
        &agent.policy,
        &program,
        Some(&mut watch),
    );
    watch.into_outcome(result)
}

fn step_inner(
    mail: &mut dyn Mail,
    (root, common, dir): (&Path, &Path, &Path),
    actor: &str,
    policy: &Policy,
    program: &Path,
    mut watch: Option<&mut DispatchWatch<'_>>,
) -> Result<Report, RunError> {
    let not_sent = |_| Ok(Report::new(WakeStatus::NotSent));
    with_mode_on_renewal_failure(mail, root, dir, actor, root, not_sent, |mode, mail| {
        if mode != Mode::Interactive {
            return Ok(Report::new(WakeStatus::ModeChanged));
        }
        let Some(snapshot) = route::status(common, actor)? else {
            return Ok(Report::new(WakeStatus::Waiting));
        };
        if snapshot.suspended || snapshot.observation_pending {
            return Ok(Report::new(WakeStatus::Suspended));
        }
        let (Some(session), Some(cwd)) = (&snapshot.session, &snapshot.cwd) else {
            return Ok(Report::new(WakeStatus::Waiting));
        };
        if !mdkg_session::projection::Projections::read(cwd)?.hooks(mdkg_session::Harness::Codex) {
            return Ok(Report::new(WakeStatus::Waiting));
        }
        if snapshot.working {
            return Ok(Report::new(WakeStatus::Busy));
        }
        let trust = mdkg_git::WorktreeTrust {
            common: Some(common.to_path_buf()),
            worktree: None,
        };
        let actor_here =
            mdkg_git::with_worktree_trust(&trust, || identity::actor_for_cwd(root, cwd))?;
        if actor_here.as_deref() != Some(actor) {
            return Err(invalid("receiver worktree no longer identifies this actor"));
        }
        state::not_installing(dir, cwd)?;
        let scope = crate::turn::lease_scope(actor);
        if mail.renew_held(&scope).is_err() {
            return Ok(Report::new(WakeStatus::NotSent));
        }
        let floor = hook_mail::try_reminded_through(common, actor, session)
            .map_err(|_| invalid("receiver reminder record is unreadable"))?;
        let kinds = crate::orchestration::agent::committed_wake_kinds(root, actor)?;
        let headers = super::wake_page_for(
            mail,
            actor,
            floor,
            policy.batch_max().min(200),
            kinds.as_deref(),
        )?;
        let session_id =
            Uuid::parse_str(session).map_err(|_| invalid("receiver session isn't a UUID"))?;
        let attempt_id = Uuid::now_v7().to_string();
        let mut reserved = None;
        let mut renewal_failed = false;
        let prepared = route::update(common, actor, |r| {
            if r.suspended || r.observation_pending || super::evidence::pending(common, actor)? {
                return Ok(Report::new(WakeStatus::Suspended));
            }
            if r.generation != snapshot.generation
                || r.session != snapshot.session
                || r.cwd != snapshot.cwd
            {
                return Ok(Report::new(WakeStatus::Waiting));
            }
            if r.working {
                return Ok(Report::new(WakeStatus::Busy));
            }
            let key = format!("codex:{session}");
            let mut result = Report::new(WakeStatus::NoMail);
            Guard::update(dir, actor, false, |guard| {
                mail.renew_held(&scope).inspect_err(|_| {
                    renewal_failed = true;
                })?;
                // The room's lease on the same event (P3LEASE): a receiver
                // never wakes its session in a room another runtime took.
                crate::supervise::room::renew().inspect_err(|_| {
                    renewal_failed = true;
                })?;
                let now = mdkg_format::time::now_ms();
                if policy
                    .loop_guard
                    .is_some_and(|g| guard.paused(&g, now).contains(&key))
                {
                    result.status = WakeStatus::Paused;
                    return Ok(());
                }
                // reserve_payload uses this same maximum wake-worthy sequence.
                // Refuse capacity/metadata before consuming the reminder; a
                // later uncertain admission write must still keep it reserved.
                if let Some(watch) = watch.as_deref_mut()
                    && let Some(through) = headers
                        .iter()
                        .filter(|h| hook_mail::wakes_for(h, kinds.as_deref()))
                        .map(|h| h.seq)
                        .max()
                {
                    watch.check_admission(&Receiver {
                        attempt_id: attempt_id.clone(),
                        session: session.clone(),
                        through,
                    })?;
                }
                reserved =
                    reserve_payload_for(common, actor, &session_id, &headers, kinds.as_deref());
                if let Some(batch) = &reserved {
                    if let Some(g) = &policy.loop_guard {
                        guard.record(g, &key, now);
                    }
                    r.last_attempt = Some(route::Attempt {
                        id: attempt_id.clone(),
                        session: session.clone(),
                        through: batch.through,
                        at_ms: now,
                        delivery: route::Delivery::DeliveryUnknown,
                    });
                    result = Report {
                        status: WakeStatus::DeliveryUnknown,
                        session: Some(session.clone()),
                        through: Some(batch.through),
                    };
                }
                Ok(())
            })?;
            Ok(result)
        });
        let report = match prepared {
            Ok(report) => report,
            Err(e) => {
                if let Some(batch) = reserved {
                    hook_mail::unclaim_reminder(
                        common,
                        actor,
                        session,
                        batch.through,
                        batch.previous,
                    );
                }
                if renewal_failed {
                    return Ok(Report::new(WakeStatus::NotSent));
                }
                return Err(e);
            }
        };
        let Some(batch) = reserved else {
            return Ok(report);
        };
        let timeout = policy
            .timeout
            .unwrap_or(Duration::from_secs(30))
            .min(Duration::from_secs(30));
        // Lookup may block (PATH/filesystem/executable loading). Finish it
        // before renewing ownership for the final admission check.
        let command = QueueCommand::prepare(program, cwd, session, &batch.line, timeout);
        let mut renewal_failed = false;
        let started = spawn_current_held(
            common,
            actor,
            &snapshot,
            || {
                if super::mode(root, dir, actor)? != Mode::Interactive {
                    return Err(invalid("receiver actor mode changed before dispatch"));
                }
                // Recheck after every preparation wait. Install publishes its
                // marker before enumerating registrations and live run leases,
                // then holds this same lease through its writes and undo.
                state::not_installing(dir, cwd)?;
                mail.renew_held(&scope)
                    .and_then(|held| crate::supervise::room::renew().map(|()| held))
                    .inspect_err(|_| {
                        renewal_failed = true;
                    })
            },
            |deadline| {
                spawn_watched(
                    command,
                    deadline,
                    watch.as_deref_mut(),
                    Receiver {
                        attempt_id: attempt_id.clone(),
                        session: session.clone(),
                        through: batch.through,
                    },
                )
            },
        );
        let (delivery, refused) = match started {
            Ok(Ok(Ok(Ok(child)))) => (
                wait_queue_held(child, || {
                    mail.renew_held(&scope)?;
                    crate::supervise::room::renew_running()
                }),
                None,
            ),
            Ok(Ok(Ok(Err(delivery)))) => (delivery, None),
            // A failed durable write may already have published admission.
            // Never roll back its reservation or retry after this error.
            Ok(Ok(Err(error))) => return Err(error),
            Ok(Err(status)) => (route::Delivery::NotSent, Some(status)),
            // Renewal refusal before process creation is definite non-delivery.
            // Let the common completion path record NotSent and unclaim once.
            Err(_) if renewal_failed => (route::Delivery::NotSent, None),
            Err(e) => {
                // No process was created; a corrupt/interrupted observation
                // must not consume the stop hook's reminder reservation.
                hook_mail::unclaim_reminder(common, actor, session, batch.through, batch.previous);
                return Err(e);
            }
        };
        // Save accounting before either cleanup can fail, and before a
        // NotSent rollback makes these headers eligible for another attempt.
        if let Some(watch) = watch {
            watch.complete(delivery)?;
        }
        if delivery == route::Delivery::NotSent {
            hook_mail::unclaim_reminder(common, actor, session, batch.through, batch.previous);
        }
        route::update(common, actor, |r| {
            if let Some(attempt) = &mut r.last_attempt
                && attempt.id == attempt_id
            {
                attempt.delivery = delivery;
            }
            Ok(())
        })?;
        Ok(Report {
            status: refused.unwrap_or(match delivery {
                route::Delivery::Queued => WakeStatus::Queued,
                route::Delivery::NotSent => WakeStatus::NotSent,
                route::Delivery::DeliveryUnknown => WakeStatus::DeliveryUnknown,
            }),
            ..report
        })
    })
}

fn read_wake<'a>(
    inputs: Option<(&'a Path, &'a Path)>,
    actor: &'a str,
) -> Result<Option<super::wake::Wake<'a>>, RunError> {
    inputs
        .map(|(common, run)| super::wake::Wake::new(common, run, actor))
        .transpose()
        .map_err(|e| RunError::io("can't watch receiver inputs", e))
}

/// Bounded header waits plus state rechecks; no model polling or body listing.
/// A mode change stops this watcher and requires restarting agents up.
pub fn supervise(
    mail: &mut dyn Mail,
    dir: &Path,
    a: &Supervised,
    how: &Up,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
) -> u64 {
    let Some(root) = a.opts.graph_root.as_deref() else {
        return 0;
    };
    let Some(common) = a.opts.common_dir.as_deref() else {
        return 0;
    };
    let program: PathBuf = a
        .opts
        .program
        .clone()
        .unwrap_or_else(|| mdkg_session::Harness::Codex.program());
    supervise_steps(
        mail,
        &a.name,
        how,
        Some((common, dir)),
        a.policy.loop_guard,
        on,
        |mail| step(mail, root, common, dir, &a.name, &a.policy, &program),
    )
}

/// The receiver watch uses saved dispatch accounting, never recounting a public
/// result whose cleanup may have failed after durable completion.
pub fn supervise_durable(
    mail: &mut dyn Mail,
    dir: &Path,
    a: &Supervised,
    how: &Up,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
    saved: &mut progress::Locked,
) -> Result<u64, RunError> {
    let mut current = saved
        .record()
        .ok_or_else(|| invalid("watch not started"))?
        .progress;
    let mut last = None;
    let mut failures = supervise::FailureBackoff::default();
    // A header wait that fails (a busy store) backs off on its own,
    // shorter scale, reset by the next wait that answers.
    let mut mail_failures = supervise::MailBackoff::default();
    loop {
        // Each step reads the repository fresh (#13066 D2).
        mdkg_git::fresh_reads();
        supervise::checkpoint(Some(saved), current)?;
        supervise::save_progress(&a.name, current);
        if supervise::stop_requested() {
            return Ok(current.ran);
        }
        if how.max_turns.is_some_and(|n| current.ran >= n) {
            supervise::note_end(supervise::End::Cap);
            return Ok(current.ran);
        }
        let inputs = a.opts.common_dir.as_deref().map(|common| (common, dir));
        let wake = match read_wake(inputs, &a.name) {
            Ok(wake) => wake,
            Err(error) => {
                on(&a.name, Event::Trouble(&error));
                if how.once {
                    return Ok(current.ran);
                }
                supervise::pause(failures.failed().max(how.pause));
                continue;
            }
        };
        let outcome = dispatch_watched(mail, dir, a, saved)?;
        current = outcome.progress;
        match outcome.result {
            Ok(report) => {
                if last.as_ref() != Some(&report) {
                    on(&a.name, Event::Wake(&report));
                }
                if report.status == WakeStatus::ModeChanged {
                    supervise::note_end(supervise::End::ModeChanged);
                }
                if report.status == WakeStatus::ModeChanged || how.once {
                    return Ok(current.ran);
                }
                let retry = report.status == WakeStatus::NotSent;
                if report.status == WakeStatus::Queued {
                    failures.succeeded();
                }
                last = Some(report);
                if retry {
                    supervise::pause(failures.failed().max(how.pause));
                    // Known unsent work retries after backoff, independently
                    // of whether newer mail wakes a long header wait.
                    continue;
                }
            }
            Err(error) => {
                on(&a.name, Event::Trouble(&error));
                if how.once {
                    return Ok(current.ran);
                }
                supervise::pause(failures.failed().max(how.pause));
                continue;
            }
        }
        if supervise::stop_requested() {
            return Ok(current.ran);
        }
        if how.max_turns.is_some_and(|n| current.ran >= n) {
            continue;
        }
        // The floor, unless the loop guard that paused the last step cools
        // down sooner: dispatch resumes within a second of its deadline.
        let cooldown = paused_cooldown(last.as_ref(), a.policy.loop_guard, Some(dir), &a.name).map(
            |(threads, left)| {
                on(&a.name, Event::Paused(&threads, Some(left)));
                left
            },
        );
        match mail.wait_headers_waking(
            &a.name,
            current.seen,
            supervise::idle_wait_secs(how.wait_secs.max(30), cooldown),
            &|| wake.as_ref().is_some_and(super::wake::Wake::changed),
        ) {
            Ok(page) => {
                mail_failures.succeeded();
                if let Some(page) = page {
                    current.seen = current.seen.max(page.cursor);
                }
            }
            Err(error) => {
                on(&a.name, Event::Trouble(&error));
                supervise::pause(mail_failures.failed().max(how.pause));
            }
        }
    }
}

/// The loop guard that paused a receiver's last step: the threads it
/// pauses, and how long until it lets the receiver dispatch again, as the
/// worker's paused report gives them. A cooldown that ended since the step
/// is zero, so dispatch resumes at once. `None` when the last step wasn't
/// paused.
fn paused_cooldown(
    last: Option<&Report>,
    guard: Option<crate::policy::LoopGuard>,
    dir: Option<&Path>,
    name: &str,
) -> Option<(Vec<String>, Duration)> {
    if last?.status != WakeStatus::Paused {
        return None;
    }
    let (guard, state) = (guard?, Guard::load(dir?, name));
    let now = mdkg_format::time::now_ms();
    let left = state.next_cooldown(&guard, now).unwrap_or(Duration::ZERO);
    Some((state.paused(&guard, now), left))
}

#[allow(clippy::too_many_arguments)]
fn supervise_steps(
    mail: &mut dyn Mail,
    name: &str,
    how: &Up,
    inputs: Option<(&Path, &Path)>,
    loop_guard: Option<crate::policy::LoopGuard>,
    on: &(dyn Fn(&str, Event<'_>) + Sync),
    mut step: impl FnMut(&mut dyn Mail) -> Result<Report, RunError>,
) -> u64 {
    let previous = supervise::load_progress(name);
    let mut ran = previous.ran;
    let mut seen = previous.seen;
    let mut last = None;
    let mut failures = supervise::FailureBackoff::default();
    // A header wait that fails (a busy store) backs off on its own,
    // shorter scale, reset by the next wait that answers.
    let mut mail_failures = supervise::MailBackoff::default();
    loop {
        // Each step reads the repository fresh (#13066 D2).
        mdkg_git::fresh_reads();
        supervise::save_progress(
            name,
            Progress {
                ran,
                seen,
                check_inbox: true,
            },
        );
        if supervise::stop_requested() {
            return ran;
        }
        if how.max_turns.is_some_and(|n| ran >= n) {
            supervise::note_end(supervise::End::Cap);
            return ran;
        }
        let wake = match read_wake(inputs, name) {
            Ok(wake) => wake,
            Err(error) => {
                on(name, Event::Trouble(&error));
                if how.once {
                    return ran;
                }
                supervise::pause(failures.failed().max(how.pause));
                continue;
            }
        };
        // Never stop a step after it has reserved delivery. Drain it and
        // record its result before observing stop again at the boundary.
        match step(mail) {
            Ok(report) => {
                if report.launched() {
                    ran += 1;
                }
                supervise::save_progress(
                    name,
                    Progress {
                        ran,
                        seen,
                        check_inbox: true,
                    },
                );
                if last.as_ref() != Some(&report) {
                    on(name, Event::Wake(&report));
                }
                if report.status == WakeStatus::ModeChanged {
                    supervise::note_end(supervise::End::ModeChanged);
                }
                if report.status == WakeStatus::ModeChanged || how.once {
                    return ran;
                }
                let retry = report.status == WakeStatus::NotSent;
                if report.status == WakeStatus::Queued {
                    failures.succeeded();
                }
                last = Some(report);
                if retry {
                    supervise::pause(failures.failed().max(how.pause));
                    // Known unsent work retries after backoff, independently
                    // of whether newer mail wakes a long header wait.
                    continue;
                }
            }
            Err(e) => {
                on(name, Event::Trouble(&e));
                if how.once {
                    return ran;
                }
                supervise::pause(failures.failed().max(how.pause));
                continue;
            }
        }
        if supervise::stop_requested() {
            return ran;
        }
        if how.max_turns.is_some_and(|n| ran >= n) {
            continue;
        }
        let cooldown = paused_cooldown(last.as_ref(), loop_guard, inputs.map(|(_, dir)| dir), name)
            .map(|(threads, left)| {
                on(name, Event::Paused(&threads, Some(left)));
                left
            });
        match mail.wait_headers_waking(
            name,
            seen,
            supervise::idle_wait_secs(how.wait_secs.max(30), cooldown),
            &|| wake.as_ref().is_some_and(super::wake::Wake::changed),
        ) {
            Ok(page) => {
                mail_failures.succeeded();
                if let Some(page) = page {
                    seen = seen.max(page.cursor);
                }
            }
            Err(e) => {
                on(name, Event::Trouble(&e));
                supervise::pause(mail_failures.failed().max(how.pause));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks;
    use mdkg_api::hook::native;
    use std::{fs, os::unix::fs::PermissionsExt};
    // Only fixture readiness/handoff waits use this; expiry assertions below
    // retain their own short deadlines.
    const STARTUP_ALLOWANCE: Duration = Duration::from_secs(30);
    const QUEUE_WATCHDOG: Duration = Duration::from_secs(60);

    /// A receiver whose last step was paused by its loop guard waits only
    /// until the guard cools down; any other step keeps the floor.
    #[test]
    fn a_paused_receiver_waits_until_its_cooldown() {
        let dir = std::env::temp_dir().join(format!("mdkg-cooldown-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&dir).unwrap();
        let guard = crate::policy::LoopGuard {
            turns: 1,
            window: Duration::from_secs(60),
        };
        Guard::update(&dir, "receiver", false, |g| {
            g.record(&guard, "codex:s", mdkg_format::time::now_ms() - 55_000);
            Ok(())
        })
        .unwrap();
        let paused = Report::new(WakeStatus::Paused);
        let (threads, left) = paused_cooldown(Some(&paused), Some(guard), Some(&dir), "receiver")
            .expect("a cooldown");
        assert_eq!(threads, vec!["codex:s".to_string()], "the report names it");
        assert!(left <= Duration::from_secs(5) && left > Duration::from_secs(3));
        assert_eq!(supervise::idle_wait_secs(600, Some(left)), 5);
        let queued = Report::new(WakeStatus::Queued);
        assert_eq!(
            paused_cooldown(Some(&queued), Some(guard), Some(&dir), "receiver"),
            None
        );
        assert_eq!(
            paused_cooldown(None, Some(guard), Some(&dir), "receiver"),
            None
        );
        assert_eq!(
            paused_cooldown(Some(&paused), None, Some(&dir), "receiver"),
            None
        );
        // The cooldown ended between the step and this read: dispatch
        // resumes at once, not after the 30 s floor.
        Guard::update(&dir, "cooled", false, |g| {
            g.record(&guard, "codex:s", mdkg_format::time::now_ms() - 61_000);
            Ok(())
        })
        .unwrap();
        let (threads, left) = paused_cooldown(Some(&paused), Some(guard), Some(&dir), "cooled")
            .expect("still the paused step's wait");
        assert!(threads.is_empty());
        assert_eq!(left, Duration::ZERO);
        assert_eq!(supervise::idle_wait_secs(600, Some(left)), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    struct LoopMail {
        ready: std::sync::mpsc::Sender<()>,
        waits: usize,
        fail_wait: bool,
    }
    impl Mail for LoopMail {
        fn wait_headers(
            &mut self,
            _: &str,
            after: Option<u64>,
            seconds: u64,
        ) -> Result<Option<mdkg_session::mail::Headers>, RunError> {
            assert_eq!(after, Some(17));
            assert_eq!(seconds, 600);
            self.waits += 1;
            self.ready.send(()).unwrap();
            supervise::pause(Duration::from_secs(600));
            if self.fail_wait {
                return Err(invalid("fixture header wait failure"));
            }
            Ok(Some(mdkg_session::mail::Headers {
                cursor: Some(23),
                ..Default::default()
            }))
        }
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            panic!("body read")
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            panic!("body wait")
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("ack")
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            panic!("claim")
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            panic!("release")
        }
        fn holder(&self) -> String {
            "fixture".into()
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("note")
        }
    }
    const PROGRESS_GRAPH: &str = "01900000-0000-7000-8000-000000000001";
    const PROGRESS_INVOCATION: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    struct DispatchMail {
        run: PathBuf,
        expected_charge: u64,
        expected_seen: u64,
        release_fails: bool,
        break_route: bool,
        pending_on_release: bool,
        held: bool,
        releases: usize,
        /// Releases of a lease already freed, which succeed as the
        /// coordinator's do: a claim gives back what a failed release may
        /// have left first.
        freed_releases: usize,
        /// `fresh_reads_count()` at each claim, where a step starts.
        claimed_at: Vec<u64>,
        /// Checks each release's saved progress; off for a run of several
        /// steps, whose counts move on.
        check_release: bool,
        /// Asks the loop to stop at this claim, so a test runs that many
        /// steps.
        stop_at: Option<(usize, supervise::Control)>,
    }
    impl Mail for DispatchMail {
        fn wait_headers(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Headers>, RunError> {
            Ok(None)
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            assert!(!self.held);
            self.held = true;
            self.claimed_at.push(mdkg_git::fresh_reads_count());
            if let Some((at, control)) = &self.stop_at
                && self.claimed_at.len() == *at
            {
                control.request_stop();
            }
            Ok(())
        }
        fn renew_held(&mut self, _: &str) -> Result<u64, RunError> {
            assert!(self.held);
            Ok(u64::MAX)
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            if !self.held {
                self.freed_releases += 1;
                return Ok(());
            }
            if !self.check_release {
                self.held = false;
                self.releases += 1;
                return Ok(());
            }
            let record: mdkg_session::progress::Record = if self.pending_on_release {
                serde_json::from_slice(
                    &fs::read(self.run.join("progress/alice.json.admitted")).unwrap(),
                )
                .unwrap()
            } else {
                mdkg_session::progress::inspect(&self.run, PROGRESS_GRAPH.parse().unwrap(), "alice")
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(record.progress.ran, 4 + self.expected_charge);
            assert_eq!(record.progress.seen, Some(self.expected_seen));
            assert_eq!(record.current_receiver.is_some(), self.pending_on_release);
            self.held = false;
            self.releases += 1;
            if self.release_fails {
                Err(invalid("fixture release failed"))
            } else {
                Ok(())
            }
        }
        fn headers(
            &mut self,
            _: &str,
            after: Option<u64>,
            _: usize,
        ) -> Result<mdkg_session::mail::Headers, RunError> {
            assert!(self.held);
            if self.break_route {
                // This is consumed by the fake executable, after admission.
                fs::write(self.run.join("break-route"), "").unwrap();
            }
            Ok(mdkg_session::mail::Headers {
                cursor: Some(29),
                more: false,
                messages: if after.is_some_and(|seq| seq >= 23) {
                    vec![]
                } else {
                    vec![mdkg_session::mail::Header {
                        seq: 23,
                        kind: "note".into(),
                        sender: "peer".into(),
                        room: None,
                        reference_ids: Vec::new(),
                    }]
                },
            })
        }
        fn holder(&self) -> String {
            "dispatch-fixture".into()
        }
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            panic!("body read")
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            panic!("body wait")
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("ack")
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("note")
        }
    }

    fn dispatch_fixture(
        script: &str,
    ) -> (Fake, Supervised, PathBuf, progress::Locked, DispatchMail) {
        let f = Fake::new(script);
        idle_route(&f);
        let root = fs::canonicalize(&f.0).unwrap();
        // Receiver admission reads the committed graph, not the fixture's
        // checkout file. Keep the same legacy config, but commit it in a real
        // repository without inheriting an outer Git index, hooks or config.
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&root)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "init.templateDir=",
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        crate::test_git::init_with(&root, "main", &["--template="]);
        git(&["add", "--", ".mdkg/config.json"]);
        git(&["commit", "-q", "-m", "fixture authority"]);
        // The linked worktree below checks out this branch.
        git(&["branch", "agent/alice"]);
        let common = root.join(".git");
        let cwd = root.join(".worktrees/alice");
        let admin = common.join("worktrees/alice");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(cwd.join(".mdkg")).unwrap();
        fs::write(admin.join("HEAD"), "ref: refs/heads/agent/alice\n").unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", cwd.join(".git").display()),
        )
        .unwrap();
        fs::write(cwd.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        fs::write(
            cwd.join(".mdkg/config.json"),
            r#"{"projections":["hooks:codex"]}"#,
        )
        .unwrap();
        route::observe(
            &common,
            "alice",
            SESSION_A,
            &cwd,
            hooks::ThreadState::Idle,
            &observation(native::HarnessEvent::SessionStart),
        )
        .unwrap();
        let dir = common.join("mdkg/run");
        fs::create_dir_all(&dir).unwrap();
        let mut saved =
            progress::Locked::open(&dir, PROGRESS_GRAPH.parse().unwrap(), "alice").unwrap();
        saved.start(PROGRESS_INVOCATION, None).unwrap();
        saved
            .checkpoint(Progress {
                ran: 4,
                seen: Some(17),
                check_inbox: true,
            })
            .unwrap();
        let agent = Supervised {
            name: "alice".into(),
            policy: Policy::default(),
            opts: crate::TurnOptions {
                graph_root: Some(root.clone()),
                common_dir: Some(common),
                program: Some(root.join("fake")),
                ..Default::default()
            },
        };
        let mail = DispatchMail {
            run: dir.clone(),
            expected_charge: 1,
            expected_seen: 17,
            release_fails: false,
            break_route: false,
            pending_on_release: false,
            held: false,
            releases: 0,
            freed_releases: 0,
            claimed_at: Vec::new(),
            check_release: true,
            stop_at: None,
        };
        (f, agent, dir, saved, mail)
    }

    #[test]
    fn durable_receiver_supervisor_uses_saved_count_even_after_release_error() {
        let (_fixture, agent, dir, mut saved, mut mail) = dispatch_fixture("exit 0");
        mail.release_fails = true;
        let how = Up {
            wait_secs: 1,
            max_turns: Some(5),
            once: true,
            pause: Duration::ZERO,
            fresh: false,
        };
        let count =
            supervise_durable(&mut mail, &dir, &agent, &how, &|_, _| (), &mut saved).unwrap();
        assert_eq!(count, 5);
        assert_eq!(mail.releases, 1);
        assert_eq!(saved.record().unwrap().progress.ran, 5);
        assert!(saved.record().unwrap().current_receiver.is_none());
        // A reconstructed loop with the same durable budget cannot dispatch a
        // sixth time, regardless of the previous public cleanup error.
        let count =
            supervise_durable(&mut mail, &dir, &agent, &how, &|_, _| (), &mut saved).unwrap();
        assert_eq!(count, 5);
        assert_eq!(mail.releases, 1);
    }

    #[test]
    fn durable_receiver_supervisor_reads_fresh_each_step() {
        let (_fixture, agent, dir, mut saved, mut mail) = dispatch_fixture("exit 0");
        mail.check_release = false;
        let how = Up {
            wait_secs: 1,
            max_turns: Some(6),
            once: false,
            pause: Duration::ZERO,
            fresh: false,
        };
        // Two steps: the loop stops at the second claim.
        let control = supervise::Control::default();
        mail.stop_at = Some((2, control.clone()));
        // Each pass reports the mock's missing header wait as trouble. More
        // than a few means the steps aren't reaching the claim: stop then,
        // rather than retry until the runner kills the test.
        let troubles = std::sync::Mutex::new(Vec::new());
        let on = |_: &str, event: Event<'_>| {
            if let Event::Trouble(error) = event {
                let mut troubles = troubles.lock().unwrap();
                troubles.push(format!("{error:?}"));
                if troubles.len() > 4 {
                    control.request_stop();
                }
            }
        };
        let before = mdkg_git::fresh_reads_count();
        supervise::with_control(Some(&control), || {
            supervise_durable(&mut mail, &dir, &agent, &how, &on, &mut saved).unwrap()
        });
        assert_eq!(
            mail.claimed_at.len(),
            2,
            "two steps ran: {:?}",
            troubles.lock().unwrap()
        );
        assert!(mail.claimed_at[0] > before, "the first step reads fresh");
        assert!(
            mail.claimed_at[1] > mail.claimed_at[0],
            "the second step reads fresh again"
        );
    }

    #[test]
    fn watched_dispatch_saves_charge_before_release_and_never_recounts_cleanup_errors() {
        for (exit, release_fails, break_route) in [
            (0, false, false),
            (1, false, false),
            (0, true, false),
            (0, false, true),
        ] {
            let script = format!(
                r#"
progress="$(dirname "$0")/.git/mdkg/run/progress/alice.json"
# Admission must be durable before the child gets control.
[ -f "$progress" ] || exit 7
cp "$progress" "$0.admission"
if [ -f "$(dirname "$0")/.git/mdkg/run/break-route" ]; then
    rm "$(dirname "$0")/.git/mdkg/hooks/receiver/alice.json"
    mkdir "$(dirname "$0")/.git/mdkg/hooks/receiver/alice.json"
fi
exit {exit}
"#
            );
            let (f, agent, dir, mut saved, mut mail) = dispatch_fixture(&script);
            mail.release_fails = release_fails;
            mail.break_route = break_route;
            let out = dispatch_watched(&mut mail, &dir, &agent, &mut saved).unwrap();
            assert_eq!(out.progress.ran, 5);
            assert_eq!(out.progress.seen, Some(17));
            assert_eq!(mail.releases, 1);
            assert!(!mail.held);
            let admitted: mdkg_session::progress::Record =
                serde_json::from_slice(&fs::read(f.0.join("fake.admission")).unwrap()).unwrap();
            let receiver = admitted.current_receiver.unwrap();
            assert_eq!(receiver.session, SESSION_A);
            assert_eq!(receiver.through, 23);
            assert_eq!(admitted.progress.ran, 4);
            assert!(admitted.current.is_none());
            assert_eq!(out.result.is_err(), release_fails || break_route);
            if let Ok(report) = out.result {
                assert_eq!(
                    report.status,
                    if exit == 0 {
                        WakeStatus::Queued
                    } else {
                        WakeStatus::DeliveryUnknown
                    }
                );
                // Successful and ambiguous dispatches both consume the queue reservation.
                let again = dispatch_watched(&mut mail, &dir, &agent, &mut saved).unwrap();
                assert_eq!(again.result.unwrap().status, WakeStatus::NoMail);
                assert_eq!(again.progress.ran, 5);
            }
        }
    }

    #[test]
    fn watched_dispatch_completion_error_preserves_reservation_and_attempts_release() {
        let script = r#"
progress="$(dirname "$0")/.git/mdkg/run/progress/alice.json"
cp "$progress" "$progress.admitted"
rm "$progress"
mkdir "$progress"
exit 0
"#;
        let (f, agent, dir, mut saved, mut mail) = dispatch_fixture(script);
        mail.pending_on_release = true;
        mail.expected_charge = 0;
        // Even a cleanup error must not replace the sticky persistence error.
        mail.release_fails = true;
        let error = dispatch_watched(&mut mail, &dir, &agent, &mut saved).unwrap_err();
        assert_ne!(error.message, "fixture release failed");
        assert_eq!(mail.releases, 1);
        assert!(!mail.held);
        let common = agent.opts.common_dir.as_ref().unwrap();
        assert_eq!(
            hook_mail::try_reminded_through(common, "alice", SESSION_A).unwrap(),
            23
        );
        let path = dir.join("progress/alice.json");
        fs::remove_dir(&path).unwrap();
        fs::rename(dir.join("progress/alice.json.admitted"), &path).unwrap();
        drop(saved);
        let mut reopened =
            progress::Locked::open(&dir, PROGRESS_GRAPH.parse().unwrap(), "alice").unwrap();
        let pending = reopened.record().unwrap().current_receiver.clone().unwrap();
        assert_eq!(pending.through, 23);
        assert!(dispatch_watched(&mut mail, &dir, &agent, &mut reopened).is_err());
        assert_eq!(mail.releases, 1); // Restart never even claims a turn.
        reopened.resume(None).unwrap();
        reopened.start(PROGRESS_INVOCATION, None).unwrap();
        mail.pending_on_release = false;
        mail.expected_charge = 1;
        mail.expected_seen = 23;
        mail.release_fails = false;
        fs::remove_file(f.0.join("fake.started")).unwrap();
        let out = dispatch_watched(&mut mail, &dir, &agent, &mut reopened).unwrap();
        assert_eq!(out.result.unwrap().status, WakeStatus::NoMail);
        // The failed release's lease is given back before the claim.
        assert_eq!(mail.freed_releases, 1);
        assert_eq!(out.progress.ran, 5);
        assert!(!f.0.join("fake.started").exists());
        assert_eq!(reopened.record().unwrap().receiver_recovery, vec![pending]);
    }

    #[test]
    fn receiver_capacity_refusal_preserves_wake_for_dispatch_after_archive() {
        let (f, agent, dir, saved, mut mail) = dispatch_fixture("exit 0");
        let mut record = saved.record().unwrap().clone();
        drop(saved);
        let old_attempt = Receiver {
            attempt_id: Uuid::now_v7().to_string(),
            session: SESSION_A.into(),
            through: 11,
        };
        // Fill the documented inline-context bound with valid retained data,
        // leaving room for the current record but not another interruption.
        loop {
            record.receiver_recovery.push(old_attempt.clone());
            if serde_json::to_vec(&(&record.recovery, &record.receiver_recovery))
                .unwrap()
                .len()
                > 144 * 1024
            {
                record.receiver_recovery.pop();
                break;
            }
        }
        let path = dir.join("progress/alice.json");
        let before = serde_json::to_vec(&record).unwrap();
        fs::write(&path, &before).unwrap();
        let mut saved =
            progress::Locked::open(&dir, PROGRESS_GRAPH.parse().unwrap(), "alice").unwrap();
        mail.expected_charge = 0;
        let error = dispatch_watched(&mut mail, &dir, &agent, &mut saved).unwrap_err();
        assert!(error.hint.as_deref().unwrap().contains("--archive-context"));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!f.0.join("fake.started").exists());
        assert_eq!(mail.releases, 1);
        let common = agent.opts.common_dir.as_ref().unwrap();
        assert_eq!(
            hook_mail::try_reminded_through(common, "alice", SESSION_A).unwrap(),
            0,
            "capacity refusal must not consume the wake reservation"
        );

        let archive = saved.archive_context(None).unwrap().archive.unwrap();
        assert_eq!(fs::read(archive).unwrap(), before);
        saved.start(PROGRESS_INVOCATION, None).unwrap();
        mail.expected_charge = 1;
        let out = dispatch_watched(&mut mail, &dir, &agent, &mut saved).unwrap();
        assert_eq!(out.result.unwrap().status, WakeStatus::Queued);
        assert_eq!(out.progress.ran, 5);
        assert!(f.0.join("fake.started").exists());
        assert_eq!(
            hook_mail::try_reminded_through(common, "alice", SESSION_A).unwrap(),
            23
        );
        let again = dispatch_watched(&mut mail, &dir, &agent, &mut saved).unwrap();
        assert_eq!(again.result.unwrap().status, WakeStatus::NoMail);
        assert_eq!(again.progress.ran, 5);
    }

    /// P3LEASE review 1 F3: an interactive wake renews the room's lease
    /// with its turn lease before it queues anything. One another runtime
    /// took sends nothing, starts no process and keeps the reminder.
    #[test]
    fn a_wake_in_a_room_another_runtime_took_is_not_sent() {
        let (f, agent, dir, mut saved, mut mail) = dispatch_fixture("exit 0");
        crate::supervise::room::hold(std::sync::Arc::new(|| {
            Err(RunError::new(
                mdkg_session::error::ErrorKind::Conflict,
                "coord.lease_held",
                "another runtime took the room",
            ))
        }));
        mail.expected_charge = 0;
        let out = dispatch_watched(&mut mail, &dir, &agent, &mut saved);
        crate::supervise::room::let_go();
        let out = out.unwrap();
        assert_eq!(out.result.unwrap().status, WakeStatus::NotSent);
        assert!(!f.0.join("fake.started").exists());
        assert_eq!(
            hook_mail::try_reminded_through(
                agent.opts.common_dir.as_ref().unwrap(),
                "alice",
                SESSION_A
            )
            .unwrap(),
            0,
            "the wake's reminder isn't consumed"
        );
    }

    #[test]
    fn watched_dispatch_missing_program_does_not_admit_or_charge() {
        let (_f, mut agent, dir, mut saved, mut mail) = dispatch_fixture("exit 0");
        agent.opts.program = Some(dir.join("missing"));
        mail.expected_charge = 0;
        let before = fs::read(dir.join("progress/alice.json")).unwrap();
        let out = dispatch_watched(&mut mail, &dir, &agent, &mut saved).unwrap();
        assert_eq!(out.result.unwrap().status, WakeStatus::NotSent);
        assert_eq!(out.progress.ran, 4);
        assert_eq!(fs::read(dir.join("progress/alice.json")).unwrap(), before);
        assert_eq!(
            hook_mail::try_reminded_through(
                agent.opts.common_dir.as_ref().unwrap(),
                "alice",
                SESSION_A
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn watched_spawn_failure_completes_zero_charge_and_pending_admission_refuses_restart() {
        let (f, _agent, dir, mut saved, _) = dispatch_fixture("exit 0");
        let admission = Receiver {
            attempt_id: Uuid::now_v7().to_string(),
            session: SESSION_A.into(),
            through: 23,
        };
        let mut watch = DispatchWatch::new(&mut saved, "alice").unwrap();
        let command = f.prepare().unwrap();
        // A proved expired deadline after durable admission cannot spawn.
        assert!(matches!(
            spawn_watched(Ok(command), 0, Some(&mut watch), admission.clone()).unwrap(),
            Err(route::Delivery::NotSent)
        ));
        watch.complete(route::Delivery::NotSent).unwrap();
        let out = watch
            .into_outcome(Ok(Report::new(WakeStatus::NotSent)))
            .unwrap();
        assert_eq!(out.progress.ran, 4);
        assert!(!f.0.join("fake.started").exists());
        let mut watch = DispatchWatch::new(&mut saved, "alice").unwrap();
        watch.admit(admission.clone()).unwrap();
        drop(watch); // Process death/early return does not synthesize completion.
        drop(saved);
        let mut reopened =
            progress::Locked::open(&dir, PROGRESS_GRAPH.parse().unwrap(), "alice").unwrap();
        assert_eq!(
            reopened.record().unwrap().current_receiver.as_ref(),
            Some(&admission)
        );
        assert!(DispatchWatch::new(&mut reopened, "alice").is_err());
        reopened.resume(None).unwrap();
        reopened.start(PROGRESS_INVOCATION, None).unwrap();
        assert_eq!(reopened.record().unwrap().progress.ran, 5);
        assert!(DispatchWatch::new(&mut reopened, "alice").is_ok());
    }

    #[test]
    fn watched_write_failure_is_fatal_and_preserves_not_sent_reservation() {
        for completion in [false, true] {
            let (f, _agent, dir, mut saved, _) = dispatch_fixture("exit 0");
            let common = f.0.join(".git");
            let previous = hook_mail::reserve_reminder(&common, "alice", SESSION_A, 23).unwrap();
            assert_eq!(previous, 0);
            let mut watch = DispatchWatch::new(&mut saved, "alice").unwrap();
            let admission = Receiver {
                attempt_id: Uuid::now_v7().to_string(),
                session: SESSION_A.into(),
                through: 23,
            };
            if completion {
                watch.admit(admission.clone()).unwrap();
            }
            let progress_path = dir.join("progress/alice.json");
            let old = fs::read(&progress_path).unwrap();
            fs::rename(&progress_path, dir.join("original-progress")).unwrap();
            fs::create_dir(&progress_path).unwrap(); // Invalid record prevents publication.
            let error = if completion {
                watch.complete(route::Delivery::NotSent).unwrap_err()
            } else {
                spawn_watched(f.prepare(), u64::MAX, Some(&mut watch), admission)
                    .err()
                    .unwrap()
            };
            fs::remove_dir(&progress_path).unwrap();
            fs::rename(dir.join("original-progress"), &progress_path).unwrap();
            assert_eq!(
                watch
                    .into_outcome(Err(invalid("later release failure")))
                    .unwrap_err(),
                error
            );
            assert_eq!(fs::read(&progress_path).unwrap(), old);
            assert_eq!(
                hook_mail::try_reminded_through(&common, "alice", SESSION_A).unwrap(),
                23
            );
            assert!(!f.0.join("fake.started").exists());
            drop(saved);
            let mut reopened =
                progress::Locked::open(&dir, PROGRESS_GRAPH.parse().unwrap(), "alice").unwrap();
            assert_eq!(
                reopened.record().unwrap().current_receiver.is_some(),
                completion
            );
            if completion {
                assert!(DispatchWatch::new(&mut reopened, "alice").is_err());
            }
        }
    }

    struct WaitScratch(PathBuf);
    impl Drop for WaitScratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn receiver_wait_case(change: Option<&str>, drain: bool, idle: Duration) {
        use crate::supervise::registry::Registered;
        use crate::supervise::stop;
        let scratch = WaitScratch(
            std::env::temp_dir().join(format!("mdkg-receiver-wait-{}", Uuid::now_v7())),
        );
        let common = scratch.0.join(".git");
        let run = common.join("mdkg/run");
        let receiver = mdkg_session::hooks::dir(&common).join("receiver");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&receiver).unwrap();
        let route = receiver.join("idle.json");
        fs::write(&route, "{}").unwrap();
        let program = scratch.0.join("wait");
        let calls = scratch.0.join("calls");
        fs::write(&program, format!("#!/bin/sh\nprintf 'wait\\n' >> '{}'\nwhile [ \"$#\" -gt 0 ]; do if [ \"$1\" = --timeout ]; then shift; timeout=$1; break; fi; shift; done\nif [ \"$timeout\" = 0 ]; then echo '{{\"schema\":\"mdkg.msg.wait.v1\",\"ok\":false,\"diagnostics\":[{{\"code\":\"msg.wait_timeout\",\"severity\":\"error\",\"message\":\"no mail\"}}]}}'; exit 6; fi\nexec /bin/sleep \"$timeout\"\n", calls.display())).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let mut mail = crate::CliMail::new(program, scratch.0.clone(), "launcher".into());
        let control = supervise::Control::default();
        let registered = std::sync::Arc::new(
            Registered::register(&run, &["idle".into()], None, None)
                .unwrap()
                .unwrap(),
        );
        control.set_supervisor(registered.clone());
        let how = Up {
            max_turns: None,
            pause: Duration::ZERO,
            ..loop_options()
        };
        let (stepped, steps) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let _stop = Stop(control.clone());
            let worker = scope.spawn(|| {
                supervise::with_control(Some(&control), || {
                    supervise::with_agent("idle", || {
                        supervise_steps(
                            &mut mail,
                            "idle",
                            &how,
                            Some((&common, &run)),
                            None,
                            &|_, event| {
                                if let Event::Trouble(error) = event {
                                    panic!("unexpected wait error: {error:?}");
                                }
                            },
                            |_| {
                                // Production's idle no-mail dispatch writes identical route
                                // bytes. That must not cause a self-wake or another child.
                                fs::write(&route, "{}").unwrap();
                                stepped.send(()).unwrap();
                                Ok(Report::new(WakeStatus::Waiting))
                            },
                        )
                    })
                })
            });
            steps.recv_timeout(STARTUP_ALLOWANCE).unwrap();
            std::thread::sleep(idle);
            // The wait looks at the store in this process: no CLI look.
            assert!(!calls.exists(), "an idle receiver starts no mail command");
            let children = std::process::Command::new("pgrep")
                .args(["-P", &std::process::id().to_string()])
                .output()
                .unwrap();
            assert!(children.stdout.is_empty(), "no child while idle");
            assert!(steps.try_recv().is_err(), "idle receiver dispatched again");
            if let Some(change) = change {
                let changed = Instant::now();
                match change {
                    "route" => fs::write(&route, "{\"changed\":true}").unwrap(),
                    "state" => {
                        fs::write(mdkg_session::state::state_path(&run, "idle"), "{}").unwrap()
                    }
                    "thread" => {
                        let threads = mdkg_session::hooks::dir(&common).join("threads");
                        fs::create_dir_all(&threads).unwrap();
                        fs::write(
                            threads.join("codex-fixture.json"),
                            serde_json::json!({"actor":"idle", "cwd":scratch.0}).to_string(),
                        )
                        .unwrap();
                    }
                    kind => {
                        let evidence = receiver.join(format!("idle.{kind}"));
                        fs::create_dir_all(&evidence).unwrap();
                        fs::write(evidence.join("marker"), "{}").unwrap();
                    }
                }
                steps
                    .recv_timeout(Duration::from_secs(1))
                    .expect("local change refreshes within one second");
                assert!(changed.elapsed() < Duration::from_secs(1));
            }
            let stopped = Instant::now();
            if drain {
                stop::write(
                    &run,
                    "idle",
                    &stop::Request::drain("fixture", "now".into(), &registered.id()),
                )
                .unwrap();
            } else {
                control.request_stop();
            }
            assert_eq!(worker.join().unwrap(), 0);
            assert!(stopped.elapsed() < Duration::from_secs(1));
        });
        drop(registered);
    }

    /// An idle receiver looks at its mail in process and starts no child,
    /// through the first 25 s of its wait.
    #[test]
    fn idle_receiver_reads_once_and_holds_no_child_until_its_safety_read() {
        receiver_wait_case(None, false, Duration::from_secs(25));
    }

    #[test]
    fn receiver_local_route_evidence_state_and_thread_changes_wake_within_one_second() {
        for change in ["route", "pending", "observed", "state", "thread"] {
            receiver_wait_case(Some(change), false, Duration::from_millis(100));
        }
    }

    #[test]
    fn receiver_stop_and_drain_cancel_long_header_wait_within_one_second() {
        for drain in [false, true] {
            receiver_wait_case(None, drain, Duration::from_millis(100));
        }
    }

    struct Stop(supervise::Control);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.request_stop();
        }
    }
    /// Header waits that fail and succeed in turn; the sixth asks the
    /// supervisor to stop.
    struct FlakyHeaders {
        control: supervise::Control,
        waits: usize,
    }
    impl Mail for FlakyHeaders {
        fn wait_headers(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Headers>, RunError> {
            self.waits += 1;
            if self.waits >= 6 {
                self.control.request_stop();
                return Ok(None);
            }
            if self.waits % 2 == 1 {
                return Err(invalid("a transient header read error"));
            }
            Ok(None)
        }
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            panic!("body read")
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            panic!("body wait")
        }
        fn import(&mut self, _: &mdkg_session::mail::Import<'_>) -> Result<String, RunError> {
            panic!("import")
        }
        fn ack(&mut self, _: &str, _: &[String], _: &str) -> Result<(), RunError> {
            panic!("ack")
        }
        fn claim(&mut self, _: &str) -> Result<(), RunError> {
            panic!("claim")
        }
        fn release(&mut self, _: &str) -> Result<(), RunError> {
            panic!("release")
        }
        fn holder(&self) -> String {
            "fixture".into()
        }
        fn release_as(&mut self, _: &str, _: &str) -> Result<(), RunError> {
            panic!("reclaim")
        }
        fn holds(&mut self, _: &str, _: &str, _: Option<&str>) -> Result<bool, RunError> {
            panic!("holds")
        }
        fn note(&mut self, _: &mdkg_session::mail::Note<'_>) -> Result<String, RunError> {
            panic!("note")
        }
    }

    #[test]
    fn a_receivers_mail_errors_and_failed_steps_back_off_on_streaks_of_their_own() {
        let control = supervise::Control::default();
        let mut mail = FlakyHeaders {
            control: control.clone(),
            waits: 0,
        };
        let how = Up {
            pause: Duration::ZERO,
            max_turns: None,
            ..loop_options()
        };
        // Steps fail and come back with nothing to send in turn; after each
        // one that comes back, the header wait fails or succeeds in turn.
        let mut steps = 0;
        let (_, pauses) = supervise::recording_pauses(|| {
            supervise::with_control(Some(&control), || {
                supervise_steps(&mut mail, "worker", &how, None, None, &|_, _| (), |_| {
                    steps += 1;
                    if steps % 2 == 1 {
                        Err(invalid("a failed step"))
                    } else {
                        Ok(Report::new(WakeStatus::NoMail))
                    }
                })
            })
        });
        let secs: Vec<u64> = pauses.iter().map(Duration::as_secs).collect();
        // Failed steps' delays grow to 300 s though good waits come between;
        // each wait error after a good wait stays at the mail backoff's
        // first delay (5 s).
        assert_eq!(secs, [30, 5, 60, 120, 5, 240, 300, 5, 300], "{secs:?}");
    }

    fn loop_options() -> Up {
        Up {
            wait_secs: 600,
            max_turns: Some(3),
            once: false,
            pause: Duration::from_secs(600),
            fresh: false,
        }
    }
    fn loop_control() -> supervise::Control {
        supervise::Control::from_progress(std::collections::BTreeMap::from([(
            "worker".into(),
            Progress {
                ran: 2,
                seen: Some(17),
                check_inbox: true,
            },
        )]))
    }

    /// A receiver that returns because its mode changed, or at its cap,
    /// says so, so its exit names that reason and not an unknown agent
    /// (#20977).
    #[test]
    fn supervise_steps_notes_why_it_returned() {
        let mut mail = DispatchMail {
            run: PathBuf::new(),
            expected_charge: 0,
            expected_seen: 0,
            release_fails: false,
            break_route: false,
            pending_on_release: false,
            held: false,
            releases: 0,
            freed_releases: 0,
            claimed_at: Vec::new(),
            check_release: true,
            stop_at: None,
        };
        let how = Up {
            pause: Duration::ZERO,
            ..loop_options()
        };
        let control = supervise::Control::default();
        supervise::with_control(Some(&control), || {
            supervise::with_agent("worker", || {
                supervise_steps(&mut mail, "worker", &how, None, None, &|_, _| (), |_| {
                    Ok(Report::new(WakeStatus::ModeChanged))
                })
            })
        });
        assert_eq!(control.ended("worker"), Some(supervise::End::ModeChanged));
        let capped = Up {
            max_turns: Some(0),
            ..how
        };
        let control = supervise::Control::default();
        supervise::with_control(Some(&control), || {
            supervise::with_agent("worker", || {
                supervise_steps(&mut mail, "worker", &capped, None, None, &|_, _| (), |_| {
                    Ok(Report::new(WakeStatus::Queued))
                })
            })
        });
        assert_eq!(control.ended("worker"), Some(supervise::End::Cap));
        assert_eq!(control.ended("other"), None);
    }

    /// A receiver's header waits that fail while the store is busy (`true`
    /// in `fails`, one per wait) and answer once it's free. It requests a
    /// stop at the end of the script and records when each wait started.
    struct BusyHeaders {
        control: supervise::Control,
        fails: Vec<bool>,
        at: Vec<std::time::Instant>,
    }
    impl Mail for BusyHeaders {
        fn wait_headers(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Headers>, RunError> {
            self.at.push(std::time::Instant::now());
            let n = self.at.len();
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
        fn inbox(&mut self, _: &str, _: usize) -> Result<mdkg_session::mail::Inbox, RunError> {
            panic!("unexpected inbox")
        }
        fn wait(
            &mut self,
            _: &str,
            _: Option<u64>,
            _: u64,
        ) -> Result<Option<mdkg_session::mail::Inbox>, RunError> {
            panic!("unexpected wait")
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

    /// The receiver's recovery from a busy store, through its own loop: two
    /// failed header waits pause 5 s then 10 s (never the turn backoff's
    /// 30 s), the next wait answers, and a later failure starts over at 5 s.
    #[test]
    fn a_receiver_whose_header_waits_fail_while_the_store_is_busy_recovers_when_it_is_free() {
        let control = supervise::Control::default();
        let mut mail = BusyHeaders {
            control: control.clone(),
            fails: vec![true, true, false, true, false],
            at: Vec::new(),
        };
        let how = Up {
            pause: Duration::from_secs(5),
            max_turns: None,
            ..loop_options()
        };
        let troubles = std::sync::atomic::AtomicUsize::new(0);
        supervise::with_control(Some(&control), || {
            supervise::with_agent("worker", || {
                supervise_steps(
                    &mut mail,
                    "worker",
                    &how,
                    None,
                    None,
                    &|_, e| {
                        if matches!(e, Event::Trouble(_)) {
                            troubles.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    },
                    |_| Ok(Report::new(WakeStatus::NoMail)),
                )
            })
        });
        assert_eq!(mail.at.len(), 5, "every wait ran");
        let gaps: Vec<f64> = mail
            .at
            .windows(2)
            .map(|w| (w[1] - w[0]).as_secs_f64())
            .collect();
        let near = |gap: f64, want: f64| gap >= want - 0.5 && gap < want + 4.0;
        assert!(near(gaps[0], 5.0), "first failure pauses 5 s: {gaps:?}");
        assert!(near(gaps[1], 10.0), "second pauses 10 s: {gaps:?}");
        assert!(gaps[2] < 4.0, "an answered wait doesn't pause: {gaps:?}");
        assert!(near(gaps[3], 5.0), "the backoff started over: {gaps:?}");
        assert_eq!(troubles.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    #[test]
    fn supervise_steps_reads_fresh_each_step() {
        let mut mail = DispatchMail {
            run: PathBuf::new(),
            expected_charge: 0,
            expected_seen: 0,
            release_fails: false,
            break_route: false,
            pending_on_release: false,
            held: false,
            releases: 0,
            freed_releases: 0,
            claimed_at: Vec::new(),
            check_release: true,
            stop_at: None,
        };
        let how = Up {
            pause: Duration::ZERO,
            max_turns: Some(2),
            ..loop_options()
        };
        let before = mdkg_git::fresh_reads_count();
        let mut seen = Vec::new();
        let ran = supervise_steps(&mut mail, "worker", &how, None, None, &|_, _| (), |_| {
            seen.push(mdkg_git::fresh_reads_count());
            Ok(Report::new(WakeStatus::Queued))
        });
        assert_eq!(ran, 2);
        assert_eq!(seen.len(), 2);
        assert!(seen[0] > before, "the first step reads fresh");
        assert!(seen[1] > seen[0], "the second step reads fresh again");
    }

    #[test]
    fn supervise_stop_drains_current_dispatch_and_saves_its_count() {
        supervise::bounded_test(
            "receiver::dispatch::tests::supervise_stop_drains_current_dispatch_and_saves_its_count",
            || {
                let control = loop_control();
                std::thread::scope(|scope| {
                    let (release, released) = std::sync::mpsc::channel::<()>();
                    // Disconnect the step before joining even if readiness fails.
                    let release = release;
                    let _stop = Stop(control.clone());
                    let (entered, pending) = std::sync::mpsc::channel();
                    let (finished, returned) = std::sync::mpsc::channel();
                    let worker_control = control.clone();
                    scope.spawn(move || {
                        supervise::with_control(Some(&worker_control), || {
                            let mut mail = LoopMail {
                                ready: entered.clone(),
                                waits: 0,
                                fail_wait: false,
                            };
                            let mut calls = 0;
                            let ran = supervise_steps(
                                &mut mail,
                                "worker",
                                &loop_options(),
                                None,
                                None,
                                &|_, _| (),
                                |_| {
                                    calls += 1;
                                    entered.send(()).unwrap();
                                    let _ = released.recv();
                                    Ok(Report {
                                        status: WakeStatus::Queued,
                                        session: Some("known-session".into()),
                                        through: Some(19),
                                    })
                                },
                            );
                            let _ = finished.send((ran, calls, mail.waits));
                        })
                    });
                    pending.recv_timeout(STARTUP_ALLOWANCE).unwrap();
                    control.request_stop();
                    assert!(matches!(
                        returned.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ));
                    drop(release);
                    assert_eq!(returned.recv_timeout(STARTUP_ALLOWANCE).unwrap(), (3, 1, 0));
                });
                assert_eq!(control.progress()["worker"].ran, 3);
                assert_eq!(control.progress()["worker"].seen, Some(17));
            },
        );
    }

    #[test]
    fn supervise_stop_wakes_header_wait_and_both_backoffs() {
        supervise::bounded_test(
            "receiver::dispatch::tests::supervise_stop_wakes_header_wait_and_both_backoffs",
            || {
                for mode in ["headers", "headers-error", "not-sent", "failure"] {
                    let control = loop_control();
                    std::thread::scope(|scope| {
                        let _stop = Stop(control.clone());
                        let (ready, waiting) = std::sync::mpsc::channel();
                        let (done, returned) = std::sync::mpsc::channel();
                        let worker_control = control.clone();
                        scope.spawn(move || {
                            supervise::with_control(Some(&worker_control), || {
                                let mut mail = LoopMail {
                                    ready: ready.clone(),
                                    waits: 0,
                                    fail_wait: mode == "headers-error",
                                };
                                let ran = supervise_steps(
                                    &mut mail,
                                    "worker",
                                    &loop_options(),
                                    None,
                                    None,
                                    &|_, _| {
                                        if !mode.starts_with("headers") {
                                            ready.send(()).unwrap();
                                        }
                                    },
                                    |_| match mode {
                                        "headers" | "headers-error" => {
                                            Ok(Report::new(WakeStatus::NoMail))
                                        }
                                        "not-sent" => Ok(Report::new(WakeStatus::NotSent)),
                                        _ => Err(invalid("fixture dispatch failure")),
                                    },
                                );
                                let _ = done.send((ran, mail.waits));
                            })
                        });
                        waiting.recv_timeout(STARTUP_ALLOWANCE).unwrap();
                        control.request_stop();
                        assert_eq!(
                            returned.recv_timeout(STARTUP_ALLOWANCE).unwrap(),
                            (2, usize::from(mode.starts_with("headers")))
                        );
                    });
                    assert_eq!(
                        control.progress()["worker"].seen,
                        Some(if mode == "headers" { 23 } else { 17 })
                    );
                }
            },
        );
    }

    fn check_queue_watchdog(started: Instant, budget: Duration) {
        assert!(
            started.elapsed() < budget,
            "test queue watchdog expired after {budget:?}"
        );
    }

    // Only test builds install this unwind cleanup. A normal return must not
    // leave a running child. Keep one owner/reaper; never signal a cached PID
    // from another thread.
    impl Drop for QueueChild {
        fn drop(&mut self) {
            if matches!(self.process.try_wait(), Ok(None)) {
                let unwinding = std::thread::panicking();
                stop_queue(self);
                assert!(
                    unwinding,
                    "fixture left a running child; production did not stop the queue"
                );
            }
        }
    }

    fn wait_success(mut child: QueueChild, budget: Duration) -> QueueChild {
        let started = Instant::now();
        loop {
            check_queue_watchdog(started, budget);
            if let Some(status) = child.process.try_wait().expect("fixture child status") {
                assert!(status.success(), "fixture child failed: {status}");
                return child;
            }
            std::thread::sleep(super::super::guard::TICK);
        }
    }

    fn wait_exited(pid: u32) {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        let pid = Pid::from_raw(pid as i32).unwrap();
        let start = Instant::now();
        while waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
        )
        .unwrap()
        .is_none()
        {
            assert!(
                start.elapsed() < STARTUP_ALLOWANCE,
                "guard did not stop the child"
            );
            std::thread::sleep(super::super::guard::TICK);
        }
    }

    fn wait_pid_gone(pid: i32) {
        use rustix::process::{Pid, test_kill_process};
        let pid = Pid::from_raw(pid).unwrap();
        let start = Instant::now();
        loop {
            match test_kill_process(pid) {
                Err(rustix::io::Errno::SRCH) => return,
                Ok(()) => {}
                Err(error) => panic!("can't inspect fixture process: {error}"),
            }
            assert!(
                start.elapsed() < STARTUP_ALLOWANCE,
                "queue descendant survived cancellation"
            );
            std::thread::sleep(super::super::guard::TICK);
        }
    }

    fn wait_for_lock<T>(probe: &fs::File, worker: &std::thread::JoinHandle<T>) {
        let started = Instant::now();
        loop {
            #[expect(
                clippy::disallowed_methods,
                reason = "probes the receiver observation lock"
            )]
            let acquired = probe.try_lock();
            match acquired {
                Ok(()) => probe.unlock().unwrap(),
                Err(fs::TryLockError::WouldBlock) => return,
                Err(e) => panic!("{e}"),
            }
            assert!(
                !worker.is_finished(),
                "dispatcher exited before registry wait"
            );
            assert!(
                started.elapsed() < STARTUP_ALLOWANCE,
                "dispatcher did not reach registry wait"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    struct Fake(PathBuf);
    impl Fake {
        fn new(script: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("mdkg-queue-{}", Uuid::now_v7()));
            fs::create_dir_all(&dir).unwrap();
            let f = Self(dir);
            f.script(script);
            f.set_clock(0);
            f
        }
        fn script(&self, script: &str) {
            fs::write(
                self.0.join("fake"),
                format!("#!/bin/sh\nprintf '%s' \"$$\" > \"$0.pid\"\nprintf started > \"$0.started\"\n{script}\n"),
            )
            .unwrap();
            fs::set_permissions(self.0.join("fake"), fs::Permissions::from_mode(0o700)).unwrap();
        }
        // Certainty tests have no expiry premise. Keep both processes' clocks
        // out of the verdict; dedicated tests advance expiry after readiness.
        fn prepare(&self) -> Result<QueueCommand, route::Delivery> {
            let mut c = QueueCommand::prepare(
                &self.0.join("fake"),
                &self.0,
                "thread",
                "header",
                STARTUP_ALLOWANCE,
            )?;
            c.spec.deadline = u64::MAX;
            c.command
                .env(super::super::guard::TEST_CLOCK, self.0.join("clock"));
            Ok(c)
        }
        fn spawn(&self) -> QueueChild {
            self.prepare().unwrap().spawn_before(u64::MAX).unwrap()
        }
        fn run(&self) -> route::Delivery {
            match self.prepare().and_then(|c| c.spawn_before(u64::MAX)) {
                Ok(child) => self.wait(child, || Ok(())),
                Err(delivery) => delivery,
            }
        }
        fn wait(
            &self,
            child: QueueChild,
            renew: impl FnMut() -> Result<(), RunError>,
        ) -> route::Delivery {
            self.wait_for(child, renew, QUEUE_WATCHDOG)
        }
        fn wait_for(
            &self,
            child: QueueChild,
            renew: impl FnMut() -> Result<(), RunError>,
            budget: Duration,
        ) -> route::Delivery {
            let started = Instant::now();
            wait_queue_held_at(child, renew, || {
                check_queue_watchdog(started, budget);
                self.clock()
            })
        }
        fn set_clock(&self, now: u64) {
            let tmp = self.0.join("next-clock");
            fs::write(&tmp, now.to_string()).unwrap();
            fs::rename(tmp, self.0.join("clock")).unwrap();
        }
        fn clock(&self) -> u64 {
            fs::read_to_string(self.0.join("clock"))
                .unwrap()
                .parse()
                .unwrap()
        }
        fn queue_pid(&self) -> i32 {
            fs::read_to_string(self.0.join("fake.pid"))
                .unwrap()
                .parse()
                .unwrap()
        }
        fn wait_started(&self, child: &mut QueueChild) {
            let start = Instant::now();
            while !self.0.join("fake.started").exists() {
                assert!(
                    child.process.try_wait().unwrap().is_none(),
                    "queue exited before readiness"
                );
                assert!(start.elapsed() < STARTUP_ALLOWANCE, "queue did not start");
                std::thread::sleep(super::super::guard::TICK);
            }
        }
    }
    #[test]
    fn normal_return_without_stopping_queue_is_reported_and_cleaned_up() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        // Mutation stand-in: return the same certainty as lease loss while
        // omitting the production stop. Fixture cleanup must not mask it.
        fn skip_stop(_child: QueueChild) -> route::Delivery {
            route::Delivery::DeliveryUnknown
        }
        let f = Fake::new("while :; do /bin/sleep 0.01; done");
        let mut child = f.spawn();
        f.wait_started(&mut child);
        let queue = f.queue_pid();
        let leader = rustix::process::Pid::from_raw(child.process.id() as i32).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| skip_stop(child)));
        wait_pid_gone(queue);
        assert_eq!(
            rustix::process::waitpid(Some(leader), rustix::process::WaitOptions::NOHANG)
                .expect_err("the leaked queue leader must still be reaped"),
            rustix::io::Errno::CHILD
        );
        let failure = result.expect_err("fixture cleanup must report the missing production stop");
        let message = failure
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| failure.downcast_ref::<&str>().copied())
            .expect("fixture failure message");
        assert!(
            message.contains("fixture left a running child; production did not stop the queue"),
            "{message}"
        );
        assert_eq!(f.clock(), 0, "cleanup must not advance simulated time");
    }

    #[test]
    fn frozen_clock_watchdog_cleans_a_hung_queue_for_both_wait_paths() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        for raw_wait in [false, true] {
            let f = Fake::new("while :; do /bin/sleep 0.01; done");
            let mut child = f.spawn();
            f.wait_started(&mut child);
            let queue = f.queue_pid();
            let leader = rustix::process::Pid::from_raw(child.process.id() as i32).unwrap();
            let failure = catch_unwind(AssertUnwindSafe(|| {
                if raw_wait {
                    let _ = wait_success(child, Duration::ZERO);
                } else {
                    let _ = f.wait_for(child, || Ok(()), Duration::ZERO);
                }
            }))
            .expect_err("the watchdog must fail a frozen-clock hang");
            let message = failure.downcast_ref::<String>().expect("watchdog message");
            assert!(message.contains("test queue watchdog expired"), "{message}");
            assert_eq!(f.clock(), 0, "watchdog must not advance simulated time");
            wait_pid_gone(queue);
            assert_eq!(
                rustix::process::waitpid(Some(leader), rustix::process::WaitOptions::NOHANG)
                    .expect_err("the watchdog must reap its direct child"),
                rustix::io::Errno::CHILD
            );
        }
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn spawn_and_exit_have_distinct_delivery_certainty() {
        let f = Fake::new("exit 0");
        assert_eq!(f.run(), route::Delivery::Queued);
        f.script("exit 1");
        assert_eq!(f.run(), route::Delivery::DeliveryUnknown);
        fs::remove_file(f.0.join("fake")).unwrap();
        assert_eq!(f.run(), route::Delivery::NotSent);
    }
    #[test]
    fn hung_queue_is_bounded_and_ambiguous() {
        let f = Fake::new("while :; do /bin/sleep 0.01; done");
        let mut child = f.spawn();
        f.wait_started(&mut child);
        let at = Instant::now();
        f.set_clock(u64::MAX);
        assert_eq!(f.wait(child, || Ok(())), route::Delivery::DeliveryUnknown);
        assert!(at.elapsed() < Duration::from_secs(3));
    }
    #[test]
    fn automatic_lookup_ignores_empty_dot_and_relative_path_entries() {
        let f = Fake::new("exit 0");
        fs::create_dir(f.0.join("bin")).unwrap();
        fs::copy(f.0.join("fake"), f.0.join("bin/fake")).unwrap();
        for path in ["", ".", "bin", ":.:bin:"] {
            assert!(executable_in(Path::new("fake"), &f.0, path.as_ref()).is_none());
        }
        let search = std::env::join_paths([Path::new("."), f.0.as_path()]).unwrap();
        assert_eq!(
            executable_in(Path::new("fake"), &f.0, &search),
            Some(f.0.join("fake"))
        );
        // A separately supplied explicit path is an operator override.
        assert_eq!(
            executable_in(Path::new("./fake"), &f.0, "".as_ref()),
            Some(f.0.join("./fake"))
        );
    }

    fn idle_route(f: &Fake) -> route::Route {
        for dir in [".git/objects", ".git/refs"] {
            fs::create_dir_all(f.0.join(dir)).unwrap();
        }
        fs::write(f.0.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            f.0.join(".git/config"),
            "[core]\nrepositoryformatversion = 0\nbare = false\n",
        )
        .unwrap();
        fs::create_dir_all(f.0.join(".mdkg")).unwrap();
        fs::write(
            f.0.join(".mdkg/config.json"),
            r#"{"projections":["hooks:codex"]}"#,
        )
        .unwrap();
        route::observe(
            &f.0,
            "alice",
            SESSION_A,
            &f.0,
            hooks::ThreadState::Idle,
            &observation(native::HarnessEvent::SessionStart),
        )
        .unwrap();
        route::read(&f.0, "alice").unwrap().unwrap()
    }

    const SESSION_A: &str = "019a1111-1111-7111-8111-111111111111";
    const SESSION_B: &str = "019a2222-2222-7222-8222-222222222222";

    fn observation(event: native::HarnessEvent) -> hooks::HookObservation {
        hooks::HookObservation {
            event: native::HookEvent::Start,
            harness_event: Some(event),
            at_ms: mdkg_format::time::now_ms(),
            start_provenance: (event == native::HarnessEvent::SessionStart)
                .then(|| native::StartProvenance::parse(Some("startup"), None)),
        }
    }

    #[test]
    fn failed_write_before_truncation_never_queues_old_thread() {
        let f = Fake::new("printf queued > invoked");
        let snapshot = idle_route(&f);
        route::begin_with(
            &f.0,
            "alice",
            SESSION_B,
            &f.0,
            &observation(native::HarnessEvent::SessionStart),
            || Err(invalid("injected open failure before truncation")),
        )
        .unwrap_err();
        // Fault leaves exactly the prior eligible bytes. A subsequent write
        // succeeds; that alone must not restore dispatch authority.
        assert_eq!(
            route::read(&f.0, "alice").unwrap().unwrap().generation,
            snapshot.generation
        );
        route::update(&f.0, "alice", |_| Ok(())).unwrap();
        let invoked = std::cell::Cell::new(false);
        assert_eq!(
            spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).unwrap(),
            Err(WakeStatus::Suspended)
        );
        assert!(!invoked.get());
    }

    #[test]
    fn crash_before_truncation_restart_never_queues_old_thread() {
        const CHILD: &str = "MDKG_RECEIVER_CRASH_FIXTURE";
        if let Some(path) = std::env::var_os(CHILD) {
            let common = PathBuf::from(path);
            let _ = route::begin_with(
                &common,
                "alice",
                SESSION_B,
                &common,
                &observation(native::HarnessEvent::SessionStart),
                || std::process::exit(73),
            );
            panic!("crash seam was not reached");
        }
        for failed_write in ["none", "witness", "registry"] {
            let f = Fake::new("printf queued > invoked");
            let snapshot = idle_route(&f);
            let witnesses = f.0.join("mdkg/hooks/receiver/alice.observed");
            let registry_lock = f.0.join("mdkg/hooks/threads.lock");
            if failed_write == "witness" {
                fs::remove_dir(&witnesses).unwrap();
                fs::write(&witnesses, "injected thread witness create failure").unwrap();
            } else if failed_write == "registry" {
                fs::remove_file(&registry_lock).unwrap();
                fs::create_dir(&registry_lock).unwrap();
            }
            let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "receiver::dispatch::tests::crash_before_truncation_restart_never_queues_old_thread", "--nocapture"])
            .env(CHILD, &f.0).env_remove(mdkg_git::TRUSTED_COMMON_DIR_ENV).env_remove(mdkg_git::TRUSTED_WORKTREE_ENV)
            .stdout(Stdio::null()).status().unwrap();
            assert_eq!(status.code(), Some(73), "{failed_write}");
            assert_eq!(
                route::read(&f.0, "alice").unwrap().unwrap().generation,
                snapshot.generation
            );
            if failed_write == "witness" {
                fs::remove_file(&witnesses).unwrap();
            }
            if failed_write == "registry" {
                fs::remove_dir(&registry_lock).unwrap();
            }
            route::update(&f.0, "alice", |_| Ok(())).unwrap();
            // This process never observed B. Either independent durable write
            // may have failed before the crash; the other still refuses A.
            let invoked = std::cell::Cell::new(false);
            assert_eq!(
                spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).unwrap(),
                Err(WakeStatus::Suspended),
                "{failed_write}"
            );
            assert!(!invoked.get());
            // Normal pruning must not erase evidence after a failed
            // witness or registry write plus crash. Advance the fixture timestamp eight
            // days, then issue a late A Stop through the real observation API.
            let later = hooks::HookObservation {
                event: native::HookEvent::Stop,
                harness_event: Some(native::HarnessEvent::Stop),
                at_ms: mdkg_format::time::now_ms() + 8 * 24 * 60 * 60 * 1000,
                start_provenance: None,
            };
            route::observe(
                &f.0,
                "alice",
                SESSION_A,
                &f.0,
                hooks::ThreadState::Idle,
                &later,
            )
            .unwrap();
            assert!(
                !f.0.join(format!("mdkg/hooks/threads/codex-{SESSION_B}.json"))
                    .exists()
            );
            let current = route::read(&f.0, "alice").unwrap().unwrap();
            assert_eq!(
                spawn_current(&f.0, "alice", &current, || invoked.set(true)).unwrap(),
                Err(WakeStatus::Suspended),
                "after pruning: {failed_write}"
            );
            assert!(!invoked.get());
        }
    }

    #[test]
    fn crash_after_marker_before_lock_never_queues_old_thread() {
        early_fault(
            "crash_after_marker_before_lock_never_queues_old_thread",
            false,
            true,
            false,
        );
    }

    #[test]
    fn lock_open_failure_never_queues_old_thread() {
        early_fault(
            "lock_open_failure_never_queues_old_thread",
            true,
            false,
            false,
        );
    }

    #[test]
    fn lock_open_failure_then_crash_never_queues_old_thread() {
        early_fault(
            "lock_open_failure_then_crash_never_queues_old_thread",
            true,
            true,
            false,
        );
    }

    #[test]
    fn first_registration_crash_after_marker_is_visible_and_resettable() {
        early_fault(
            "first_registration_crash_after_marker_is_visible_and_resettable",
            false,
            true,
            true,
        );
    }

    fn early_fault(test: &str, lock_failure: bool, crash: bool, first: bool) {
        const CHILD: &str = "MDKG_RECEIVER_EARLY_FAULT";
        if let Some(path) = std::env::var_os(CHILD) {
            let common = PathBuf::from(path);
            let result = route::begin_at(
                &common,
                "alice",
                SESSION_B,
                &common,
                &observation(native::HarnessEvent::SessionStart),
                || {
                    if crash && !lock_failure {
                        std::process::exit(74);
                    }
                    Ok(())
                },
                || panic!("route work must not be reached"),
            );
            assert!(result.unwrap_err().message.contains("lock receiver route"));
            if crash {
                std::process::exit(74);
            }
            return;
        }
        let f = Fake::new("exit 0");
        let snapshot = (!first).then(|| idle_route(&f));
        let lock = f.0.join("mdkg/hooks/receiver/alice.lock");
        if lock_failure {
            fs::remove_file(&lock).unwrap();
            fs::create_dir(&lock).unwrap();
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("receiver::dispatch::tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD, &f.0)
            .env_remove(mdkg_git::TRUSTED_COMMON_DIR_ENV)
            .env_remove(mdkg_git::TRUSTED_WORKTREE_ENV)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(if crash { 74 } else { 0 }));
        if lock_failure {
            fs::remove_dir(&lock).unwrap();
        }
        // No registry or route write by B was needed to retain the latch.
        assert!(
            !f.0.join(format!("mdkg/hooks/threads/codex-{SESSION_B}.json"))
                .exists()
        );
        assert!(route::actors(&f.0).contains(&"alice".into()));
        let visible = route::status(&f.0, "alice").unwrap().unwrap();
        assert!(visible.observation_pending);
        if let Some(snapshot) = snapshot {
            assert_eq!(
                route::read(&f.0, "alice").unwrap().unwrap().generation,
                snapshot.generation
            );
            route::update(&f.0, "alice", |_| Ok(())).unwrap();
            let invoked = std::cell::Cell::new(false);
            assert_eq!(
                spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).unwrap(),
                Err(WakeStatus::Suspended)
            );
            assert!(!invoked.get());
        } else {
            assert!(route::read(&f.0, "alice").unwrap().is_none());
            assert!(visible.session.is_none());
            route::reset(&f.0, "alice").unwrap();
            assert_eq!(
                fs::read_dir(f.0.join("mdkg/hooks/receiver/alice.pending"))
                    .unwrap()
                    .count(),
                0
            );
            assert!(
                route::read(&f.0, "alice")
                    .unwrap()
                    .unwrap()
                    .observation_pending
            );
        }
    }

    #[test]
    fn corrupt_route_repeated_observations_keep_bounded_evidence() {
        let f = Fake::new("exit 0");
        idle_route(&f);
        let file = f.0.join("mdkg/hooks/receiver/alice.json");
        fs::write(&file, "{").unwrap();
        for _ in 0..200 {
            assert!(
                route::begin_observation(
                    &f.0,
                    "alice",
                    SESSION_B,
                    &f.0,
                    &observation(native::HarnessEvent::SessionStart)
                )
                .is_err()
            );
        }
        assert_eq!(
            fs::read_dir(f.0.join("mdkg/hooks/receiver/alice.pending"))
                .unwrap()
                .count(),
            65
        );
        assert_eq!(
            fs::read_dir(f.0.join("mdkg/hooks/receiver/alice.observed"))
                .unwrap()
                .count(),
            64
        );
        route::reset(&f.0, "alice").unwrap();
        assert_eq!(
            fs::read_dir(f.0.join("mdkg/hooks/receiver/alice.pending"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn overflow_survives_completion_and_stale_ticket_cannot_clear_reused_slot() {
        let f = Fake::new("exit 0");
        idle_route(&f);
        let obs = observation(native::HarnessEvent::UserPromptSubmit);
        let tickets: Vec<_> = (0..64)
            .map(|_| route::begin_observation(&f.0, "alice", SESSION_A, &f.0, &obs).unwrap())
            .collect();
        assert!(route::begin_observation(&f.0, "alice", SESSION_B, &f.0, &obs).is_err());
        for ticket in tickets {
            route::finish_observation(&f.0, "alice", ticket, hooks::ThreadState::Idle).unwrap();
        }
        assert!(
            route::status(&f.0, "alice")
                .unwrap()
                .unwrap()
                .observation_pending
        );
        route::reset(&f.0, "alice").unwrap();
        let old = route::begin_observation(&f.0, "alice", SESSION_A, &f.0, &obs).unwrap();
        route::reset(&f.0, "alice").unwrap();
        let new = route::begin_observation(&f.0, "alice", SESSION_A, &f.0, &obs).unwrap();
        assert!(route::finish_observation(&f.0, "alice", old, hooks::ThreadState::Idle).is_err());
        assert!(
            route::status(&f.0, "alice")
                .unwrap()
                .unwrap()
                .observation_pending
        );
        route::finish_observation(&f.0, "alice", new, hooks::ThreadState::Idle).unwrap();
        assert_eq!(
            fs::read_dir(f.0.join("mdkg/hooks/receiver/alice.pending"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn registry_changes_and_corruption_refuse_final_spawn() {
        let f = Fake::new("exit 0");
        let snapshot = idle_route(&f);
        let registry =
            f.0.join(format!("mdkg/hooks/threads/codex-{SESSION_A}.json"));
        let original = fs::read(&registry).unwrap();
        fs::write(&registry, "{").unwrap();
        let invoked = std::cell::Cell::new(false);
        assert!(spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).is_err());
        assert!(!invoked.get());
        fs::write(&registry, original).unwrap();
        // An independent working observation after preparation blocks even
        // when the route bytes/generation did not change.
        hooks::record_thread(
            &f.0,
            &hooks::Thread::observed(
                "alice".into(),
                "codex".into(),
                SESSION_A.into(),
                f.0.clone(),
                hooks::ThreadState::Working,
                observation(native::HarnessEvent::UserPromptSubmit),
            ),
        )
        .unwrap();
        assert!(matches!(
            spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).unwrap(),
            Err(WakeStatus::Suspended | WakeStatus::Busy)
        ));
        assert!(!invoked.get());
        let f = Fake::new("exit 0");
        let snapshot = idle_route(&f);
        // General registry-only evidence still matters: no pending marker or
        // retained witness is present in this independent-observer case.
        hooks::record_thread(
            &f.0,
            &hooks::Thread::observed(
                "alice".into(),
                "codex".into(),
                SESSION_B.into(),
                f.0.clone(),
                hooks::ThreadState::Working,
                observation(native::HarnessEvent::SessionStart),
            ),
        )
        .unwrap();
        assert_eq!(
            spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).unwrap(),
            Err(WakeStatus::Suspended)
        );
        assert!(!invoked.get());
    }

    #[test]
    fn switch_between_preparation_and_spawn_never_invokes_the_spawn_callback() {
        let f = Fake::new("exit 0");
        let snapshot = idle_route(&f);
        route::update(&f.0, "alice", |r| {
            r.generation += 1;
            r.suspended = true;
            Ok(())
        })
        .unwrap();
        let invoked = std::cell::Cell::new(false);
        assert_eq!(
            spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).unwrap(),
            Err(WakeStatus::Suspended)
        );
        assert!(!invoked.get());
        // Even a complete same-session update invalidates the old preparation.
        route::update(&f.0, "alice", |r| {
            r.suspended = false;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            spawn_current(&f.0, "alice", &snapshot, || invoked.set(true)).unwrap(),
            Err(WakeStatus::Waiting)
        );
        assert!(!invoked.get());
    }

    #[test]
    fn observation_lock_covers_spawn_but_is_released_before_waiting() {
        let f = Fake::new("exit 0");
        let snapshot = idle_route(&f);
        let common = f.0.clone();
        let (enter, entering) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            entering.recv().unwrap();
            route::update(&common, "alice", |r| {
                r.suspended = true;
                Ok(())
            })
            .unwrap();
            done.send(()).unwrap();
        });
        let child = spawn_current(&f.0, "alice", &snapshot, || {
            enter.send(()).unwrap();
            let lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(f.0.join("mdkg/hooks/receiver/alice.lock"))
                .unwrap();
            #[expect(
                clippy::disallowed_methods,
                reason = "checks the receiver observation lock covers spawn"
            )]
            let acquired = lock.try_lock();
            assert!(
                matches!(acquired, Err(fs::TryLockError::WouldBlock)),
                "observation lock must cover spawn regardless of writer scheduling"
            );
            f.prepare().and_then(|c| c.spawn_before(u64::MAX))
        })
        .unwrap()
        .unwrap()
        .unwrap();
        // The status writer can now finish even though the queue child has
        // not been waited for, avoiding a child-hook/parent lock deadlock.
        finished.recv_timeout(STARTUP_ALLOWANCE).unwrap();
        writer.join().unwrap();
        assert_eq!(f.wait(child, || Ok(())), route::Delivery::Queued);
    }
    #[test]
    fn lease_loss_during_final_registry_wait_refuses_spawn() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let f = Fake::new("printf queued > invoked");
        let snapshot = idle_route(&f);
        let registry = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(f.0.join("mdkg/hooks/threads.lock"))
            .unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "holds the receiver thread-evidence lock"
        )]
        registry.lock().unwrap();
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(f.0.join("mdkg/hooks/receiver/alice.lock"))
            .unwrap();
        let owns = Arc::new(AtomicBool::new(true));
        let control = owns.clone();
        let common = f.0.clone();
        let dispatcher = std::thread::spawn(move || {
            spawn_current_held(
                &common,
                "alice",
                &snapshot,
                || {
                    if owns.load(Ordering::SeqCst) {
                        Ok(u64::MAX)
                    } else {
                        Err(invalid("lease lost"))
                    }
                },
                |_| panic!("must not spawn after lease loss"),
            )
        });
        wait_for_lock(&probe, &dispatcher);
        control.store(false, Ordering::SeqCst);
        registry.unlock().unwrap();
        assert!(dispatcher.join().unwrap().is_err());
    }

    #[test]
    fn native_guard_termination_cleans_queue_under_dash_and_bash() {
        use rustix::process::{
            Pid, Signal, WaitId, WaitIdOptions, kill_process, test_kill_process, waitid,
        };

        // Keep the direct group leader unreaped until cleanup. Even after it
        // exits, this owns its PID and prevents group-id reuse while testing.
        struct OwnedGroup(QueueChild);
        impl Drop for OwnedGroup {
            fn drop(&mut self) {
                stop_queue(&mut self.0);
            }
        }

        for shell in ["/bin/sh", "/bin/dash", "/bin/bash"] {
            if !Path::new(shell).is_file() {
                continue;
            }
            let f = Fake::new(
                "printf '%s' \"$PPID\" > native.pid; while [ ! -e release ]; do /bin/sleep 0.01; done; printf LATE > delivered",
            );
            let mut prepared = f.prepare().unwrap();
            // Run the production script and native guard with a different
            // shell; no production shell/clock selector is added. The local
            // standalone Dash lacks -p; privilege mode is not under test.
            assert_eq!(
                prepared.command.get_args().next(),
                Some(std::ffi::OsStr::new("-p"))
            );
            let mut command = Command::new(shell);
            command
                .args(prepared.command.get_args().skip(1))
                .current_dir(&f.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(f.0.join("supervisor.stderr")).unwrap())
                .process_group(0);
            for (key, value) in prepared.command.get_envs() {
                match value {
                    Some(value) => {
                        command.env(key, value);
                    }
                    None => {
                        command.env_remove(key);
                    }
                }
            }
            prepared.command = command;
            let owned = OwnedGroup(prepared.spawn_before(u64::MAX).unwrap());
            let leader = Pid::from_raw(owned.0.process.id() as i32).unwrap();
            let started = Instant::now();
            let native = loop {
                if let Some(pid) = fs::read_to_string(f.0.join("native.pid"))
                    .ok()
                    .and_then(|text| text.parse().ok())
                    .and_then(Pid::from_raw)
                {
                    break pid;
                }
                assert!(
                    started.elapsed() < STARTUP_ALLOWANCE,
                    "{shell}: native guard did not become ready"
                );
                let status = waitid(
                    WaitId::Pid(leader),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
                )
                .unwrap();
                assert!(
                    status.is_none(),
                    "{shell}: group exited before readiness: {status:?}: {}",
                    fs::read_to_string(f.0.join("supervisor.stderr")).unwrap()
                );
                std::thread::sleep(super::super::guard::TICK);
            };
            let queue = Pid::from_raw(f.queue_pid()).unwrap();
            kill_process(native, Signal::TERM).expect("terminate only native guard");
            // This test never runs the receiver wait loop. Only the production
            // shell supervisor can cancel the queue after native-guard death.
            let started = Instant::now();
            let status = loop {
                if let Some(status) = waitid(
                    WaitId::Pid(leader),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
                )
                .unwrap()
                {
                    break status;
                }
                assert!(
                    started.elapsed() < STARTUP_ALLOWANCE,
                    "{shell}: supervisor did not stop"
                );
                std::thread::sleep(super::super::guard::TICK);
            };
            assert!(
                status.killed(),
                "{shell}: supervisor did not kill its group: {status:?}: {}",
                fs::read_to_string(f.0.join("supervisor.stderr")).unwrap()
            );
            loop {
                match test_kill_process(queue) {
                    Err(rustix::io::Errno::SRCH) => break,
                    Ok(()) => (),
                    Err(error) => panic!("{shell}: queue lookup failed: {error}"),
                }
                assert!(
                    started.elapsed() < STARTUP_ALLOWANCE,
                    "{shell}: queue survived native guard termination"
                );
                std::thread::sleep(super::super::guard::TICK);
            }
            // Assert cancellation before fixture cleanup, so cleanup cannot
            // turn a missing production kill into a passing result.
            fs::write(f.0.join("release"), "go").unwrap();
            assert!(
                !f.0.join("delivered").exists(),
                "{shell}: queue delivered late"
            );
            drop(owned);
        }
    }

    #[test]
    fn queue_renews_ownership_and_stops_on_loss_without_retry() {
        let f = Fake::new(
            "while [ ! -e release ]; do /bin/sleep 0.01; done; printf delivered > delivered",
        );
        let mut child = f.spawn();
        f.wait_started(&mut child);
        let queue = f.queue_pid();
        let mut renewals = 0;
        let delivery = f.wait(child, || {
            renewals += 1;
            if renewals < 3 {
                Ok(())
            } else {
                Err(invalid("lease lost"))
            }
        });
        assert_eq!(delivery, route::Delivery::DeliveryUnknown);
        assert_eq!(renewals, 3);
        wait_pid_gone(queue);
        fs::write(f.0.join("release"), "go").unwrap();
        assert!(!f.0.join("delivered").exists());
    }

    #[test]
    fn blocked_renewal_cannot_extend_queue_beyond_admitted_lease() {
        let f = Fake::new(
            "while [ ! -e release ]; do /bin/sleep 0.01; done; printf delivered > delivered",
        );
        let timeout = Duration::from_secs(5);
        let mut child = f.spawn();
        f.wait_started(&mut child);
        let queue = f.queue_pid();
        let pid = child.process.id();
        let delivery = f.wait(child, || {
            f.set_clock(u64::MAX);
            // Keep the receiver inside renewal until the independent guard
            // exits. An omitted guard deadline check fails this barrier.
            wait_exited(pid);
            Ok(())
        });
        assert_eq!(delivery, route::Delivery::DeliveryUnknown);
        wait_pid_gone(queue);
        fs::write(f.0.join("release"), "go").unwrap();
        assert!(!f.0.join("delivered").exists());
        assert!(matches!(
            spawn_queue_before(
                &f.0.join("fake"),
                &f.0,
                "thread",
                "header",
                timeout,
                mdkg_format::time::now_ms()
            ),
            Err(route::Delivery::NotSent)
        ));
    }

    #[test]
    fn pause_after_final_ownership_check_cannot_restart_deadline() {
        let f = Fake::new("printf queued > invoked");
        let snapshot = idle_route(&f);
        // Resolve both executables and prepare the command before renewal.
        let prepared = QueueCommand::prepare(
            &f.0.join("fake"),
            &f.0,
            SESSION_A,
            "headers",
            Duration::from_secs(5),
        )
        .unwrap();
        let mut checked = false;
        let result = spawn_current_held(
            &f.0,
            "alice",
            &snapshot,
            || {
                checked = true;
                Ok(mdkg_format::time::now_ms() + 100)
            },
            |deadline| {
                // Models descheduling after ownership verification, before
                // process creation. Neither the guard nor Codex may launch.
                std::thread::sleep(Duration::from_millis(150));
                prepared.spawn_before(deadline)
            },
        )
        .unwrap();
        assert!(checked);
        assert!(matches!(result, Ok(Err(route::Delivery::NotSent))));
        assert!(!f.0.join("invoked").exists());
    }

    #[test]
    fn successful_exit_observed_after_absolute_deadline_is_unknown() {
        let f = Fake::new("exit 0");
        assert_eq!(f.run(), route::Delivery::Queued);
        let child = f.spawn();
        // Confirm success occurred in time, then suspend the receiver's
        // receipt processing. It must still refuse a post-deadline success.
        let child = wait_success(child, QUEUE_WATCHDOG);
        f.set_clock(u64::MAX);
        assert_eq!(f.wait(child, || Ok(())), route::Delivery::DeliveryUnknown);
    }

    #[test]
    fn guard_does_not_pass_child_exit_125_as_non_delivery_proof() {
        let f = Fake::new("exit 125");
        assert_eq!(f.run(), route::Delivery::DeliveryUnknown);
    }

    #[test]
    fn marker_after_registry_reconciliation_refuses_spawn() {
        let f = Fake::new("printf queued > invoked");
        let snapshot = idle_route(&f);
        let result = spawn_current_held(
            &f.0,
            "alice",
            &snapshot,
            || {
                // Renewal follows registry reconciliation, with both locks
                // held. Inject here instead of hoping a worker passed the
                // initial pending check during a fixed readiness sleep. The
                // final admission check must catch even this later marker.
                route::begin_at(
                    &f.0,
                    "alice",
                    SESSION_B,
                    &f.0,
                    &observation(native::HarnessEvent::SessionStart),
                    || Err(invalid("injected death after durable marker")),
                    || panic!("route work must not happen"),
                )
                .unwrap_err();
                assert!(super::super::evidence::pending(&f.0, "alice").unwrap());
                Ok(u64::MAX)
            },
            |_| panic!("must not spawn after the marker"),
        )
        .unwrap();
        assert_eq!(result, Err(WakeStatus::Suspended));
    }
}
