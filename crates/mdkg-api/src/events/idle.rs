//! K8: `msg watch` with `idle_wal: wait` on a store that may be an idle WAL
//! (no -wal, no -shm), in a process that forbids every store write (the
//! CLI's `--read-only`).
//! `docs/design/k8-idle-wal-watch.md`.
//!
//! The stream reads through [`mdkg_coord_sqlite::idle_look::look`], which
//! never makes or writes a file. Its start is fixed inside the open, from a
//! look that was admitted (R4); a look the store changed under is read
//! again at once, and a busy one or a half pair waits for the next wake:
//! a ring, the doorbell's safety look, or the ring a writer's close gives
//! once the store is idle (N2). No timer of its own.

use std::path::{Path, PathBuf};
use std::time::Instant;

use mdkg_coord_sqlite::StoreError;
use mdkg_coord_sqlite::events::{Checkpoints, ReadError, Reader};
use mdkg_coord_sqlite::idle_look::{self, Branch, Failed, Looked, SupportError};
use mdkg_coord_sqlite::wake::{Waiter, Woke};
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{ErrorKind, GraphError};
use rusqlite::Connection;

use crate::Call;

/// Discards in a row, with no side file appearing (a write from outside
/// SQLite), after which a look waits for the next wake instead of reading
/// again at once (design §5: "After 2 discards in a row with S′ empty, it
/// waits for the next wake").
const MOST_DISCARDS: u32 = 2;

/// The watch's state between its looks.
#[derive(Debug)]
pub(super) struct Idle {
    /// The original store path (checked for routing beside a link, K8 F3).
    store: PathBuf,
    /// The store's file, links resolved: SQLite names its side files after it.
    path: PathBuf,
    /// Consecutive discards with no side files present since the last wake or
    /// non-discard outcome.
    discards: u32,
    /// The last failure of a stable idle read: surfaced only when the
    /// immediately following look is stable too and gives the same error.
    stable: Option<String>,
    /// The notes given, each once per watch.
    noted_idle: bool,
    noted_half: bool,
}

/// What a look tells the stream to do.
#[derive(Debug)]
pub(super) enum Step<T> {
    /// The look stood: here is what it read.
    Found(T),
    /// Read again at once.
    Again,
    /// Wait for the next wake.
    Wait,
}

/// The mode's refusal where it can't hold its guarantee.
fn unsupported(why: &str) -> GraphError {
    GraphError::new(
        ErrorKind::Usage,
        Diagnostic::error(
            Code::ApiIdleWalUnsupported,
            format!("idle_wal=wait isn't available here: {why}; nothing was read"),
        ),
    )
    .with_hint("run `msg watch --read-only --idle-wal=wait` from the CLI, or leave idle_wal out")
}

impl Idle {
    /// The mode for the store at `store`, or its refusal: on a Unix host,
    /// in a process that forbids every store write, on a known-local
    /// filesystem. Preserves absent-store, dangling-link and routing refusals
    /// instead of turning them into `api.idle_wal_unsupported` (K8 F3).
    pub(super) fn new(store: &Path, root: &Path) -> Result<Self, GraphError> {
        idle_look::check_supported(store).map_err(|error| match error {
            SupportError::Unsupported(why) => unsupported(&why),
            SupportError::Store(error) => crate::store::store_error_in(error, Some(root)),
        })?;
        let path =
            idle_look::resolve(store).map_err(|e| crate::store::store_error_in(e, Some(root)))?;
        Ok(Self {
            store: store.to_path_buf(),
            path,
            discards: 0,
            stable: None,
            noted_idle: false,
            noted_half: false,
        })
    }

    /// One look, running `read`, and what the stream does next. A stable
    /// look's failure is surfaced only when the next look is stable too and
    /// gives the same error.
    pub(super) fn look<T>(
        &mut self,
        notes: &mut Vec<Diagnostic>,
        read: impl FnOnce(&Connection) -> Result<T, ReadError>,
    ) -> Result<Step<T>, ReadError> {
        if self.store != self.path && mdkg_coord_sqlite::managed::store_routed(&self.store) {
            self.discards = 0;
            self.stable = None;
            return Err(ReadError::Store(StoreError::Routed));
        }
        let outcome = idle_look::look(&self.path, read);
        self.step(outcome, notes)
    }

    /// Updates retry and stable-error state for a single look's outcome
    /// (design §3, §5; K8 F4).
    fn step<T>(
        &mut self,
        outcome: Result<Looked<T>, Failed<ReadError>>,
        notes: &mut Vec<Diagnostic>,
    ) -> Result<Step<T>, ReadError> {
        match outcome {
            Ok(Looked::Admitted(found, branch)) => {
                self.discards = 0;
                self.stable = None;
                if branch == Branch::Idle && !std::mem::replace(&mut self.noted_idle, true) {
                    notes.push(Diagnostic::new(
                        Code::StoreReadIdleWal,
                        Severity::Info,
                        "the WAL coordinator is idle (no -wal or -shm); the watch read its main \
                         file under a shared lock, writing nothing",
                    ));
                }
                Ok(Step::Found(found))
            }
            Ok(Looked::Discarded { sides }) => {
                self.stable = None;
                if sides {
                    self.discards = 0;
                    return Ok(Step::Again);
                }
                self.discards += 1;
                if self.discards < MOST_DISCARDS {
                    Ok(Step::Again)
                } else {
                    // Waiting for the next wake starts a fresh discard budget
                    // on that wake.
                    self.discards = 0;
                    Ok(Step::Wait)
                }
            }
            Ok(Looked::Busy) => {
                self.discards = 0;
                self.stable = None;
                Ok(Step::Wait)
            }
            Ok(Looked::HalfPair(missing)) => {
                self.discards = 0;
                self.stable = None;
                if !std::mem::replace(&mut self.noted_half, true) {
                    notes.push(Diagnostic::new(
                        Code::StoreReadWouldCreate,
                        Severity::Info,
                        format!(
                            "the coordinator store has no {missing} beside it; the watch waits \
                             for a writer to make it, and creates nothing"
                        ),
                    ));
                }
                Ok(Step::Wait)
            }
            Err(Failed { error, idle: true }) => {
                self.discards = 0;
                let seen = format!("{error:?}");
                if self.stable.as_deref() == Some(seen.as_str()) {
                    self.stable = None;
                    return Err(error);
                }
                self.stable = Some(seen);
                Ok(Step::Again)
            }
            Err(Failed { error, .. }) => {
                self.discards = 0;
                self.stable = None;
                Err(error)
            }
        }
    }
}

/// The reader a watch starts from, fixed inside its open (R4, N4), and the
/// doorbell waiter armed before its first look so the subscription keeps it
/// without re-arming (§4 step 1). Loops until a look is admitted, honouring
/// the call's cancel and deadline (`api.draining`, K8 F5).
pub(super) fn start(
    call: &Call,
    idle: &mut Idle,
    store: &Path,
    graph: &str,
    after: Option<&str>,
    checkpoints: &Checkpoints,
    notes: &mut Vec<Diagnostic>,
) -> Result<(Reader, Waiter), (GraphError, Option<String>)> {
    let mut waiter = Waiter::arm_for(store, None).with_safety_poll(call.wake_safety_poll());
    let bell = call
        .inputs
        .cancel
        .as_deref()
        .and_then(|flag| crate::sub::CancelBell::on(flag, &mut waiter));
    let cancel = call.inputs.cancel.clone();
    let stop = move || {
        cancel
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst))
    };
    let deadline = call.inputs.deadline;
    let path = idle.path.clone();
    loop {
        if stop() {
            return Err((drained(), None));
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err((deadline_exceeded(), None));
        }
        let read =
            |conn: &Connection| Reader::open_on(conn, &path, graph, after, checkpoints.clone());
        match idle.look(notes, read) {
            Ok(Step::Found(reader)) => {
                if stop() {
                    return Err((drained(), None));
                }
                if deadline.is_some_and(|at| Instant::now() >= at) {
                    return Err((deadline_exceeded(), None));
                }
                drop(bell);
                return Ok((reader, waiter));
            }
            Ok(Step::Again) => {
                if stop() {
                    return Err((drained(), None));
                }
                if deadline.is_some_and(|at| Instant::now() >= at) {
                    return Err((deadline_exceeded(), None));
                }
                continue;
            }
            Ok(Step::Wait) => {}
            Err(e) => {
                if stop() {
                    return Err((drained(), None));
                }
                return Err(super::read_error(e, call.folder()));
            }
        }
        if stop() {
            return Err((drained(), None));
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err((deadline_exceeded(), None));
        }
        match waiter.wait(deadline, Some(&stop)) {
            Woke::Stopped => return Err((drained(), None)),
            Woke::Deadline => return Err((deadline_exceeded(), None)),
            Woke::Rung | Woke::Safety | Woke::Stale => {}
        }
    }
}

/// The refusal of an open its interface cancelled while it waited.
pub(super) fn drained() -> GraphError {
    GraphError::new(
        ErrorKind::Conflict,
        Diagnostic::error(
            Code::ApiDraining,
            "the watch was stopped while it waited to start: its caller went away, or the \
             server is stopping",
        ),
    )
    .with_hint("open the watch again")
}

/// The refusal of an open whose caller deadline passed before a look stood.
pub(super) fn deadline_exceeded() -> GraphError {
    GraphError::new(
        ErrorKind::Conflict,
        Diagnostic::error(
            Code::ApiDraining,
            "the watch reached its deadline while waiting for the store to become readable",
        ),
    )
    .with_hint("open the watch again")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord_sqlite::StoreError;

    /// An idle WAL store under a fresh temporary folder, no process
    /// holding it, and the watch state for it.
    fn idle_store() -> (PathBuf, Idle) {
        let dir =
            std::env::temp_dir().join(format!("mdkg-api-k8-idle-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("coord.sqlite");
        drop(mdkg_coord_sqlite::Store::open(&path, 1000).unwrap());
        let resolved = idle_look::resolve(&path).unwrap();
        let idle = Idle {
            store: path,
            path: resolved,
            discards: 0,
            stable: None,
            noted_idle: false,
            noted_half: false,
        };
        (dir, idle)
    }

    fn torn(_: &Connection) -> Result<(), ReadError> {
        Err(ReadError::Store(StoreError::Log("torn".into())))
    }

    /// An error from a stable look is read again first, and surfaced only
    /// when the next stable look gives the same; a look that stands in
    /// between forgets it. The idle note is given once. Isolated in a child
    /// process because `idle_look::look` enforces process-wide
    /// `forbid_store_writes()`.
    #[test]
    fn k8_error_only_when_stable_twice() {
        const CHILD: &str = "events::idle::tests::k8_error_only_when_stable_twice_child";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD, "--ignored", "--test-threads=1"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr),
        );
    }

    #[test]
    #[ignore = "run by k8_error_only_when_stable_twice in an isolated process"]
    fn k8_error_only_when_stable_twice_child() {
        let (dir, mut idle) = idle_store();
        mdkg_coord_sqlite::forbid_store_writes();
        let mut notes = Vec::new();
        assert!(matches!(idle.look(&mut notes, torn), Ok(Step::Again)));
        assert!(matches!(
            idle.look(&mut notes, |_| Ok(())),
            Ok(Step::Found(()))
        ));
        assert!(matches!(idle.look(&mut notes, torn), Ok(Step::Again)));
        assert!(matches!(
            idle.look(&mut notes, torn),
            Err(ReadError::Store(_))
        ));
        assert!(matches!(
            idle.look(&mut notes, |_| Ok(())),
            Ok(Step::Found(()))
        ));
        let idle_notes = notes
            .iter()
            .filter(|n| n.code == Code::StoreReadIdleWal && n.severity == Severity::Info)
            .count();
        assert_eq!(idle_notes, 1, "{notes:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// F4 regression: intervening `Busy`, `HalfPair`, or `Discarded` looks
    /// clear `stable` so non-consecutive stable errors never terminate the
    /// watch; discards with `sides: true` never consume the no-side discard
    /// budget; and exhausting the no-side discard budget resets it on `Wait`
    /// so the next wake retries immediately instead of going straight back to
    /// sleep. Half-pair notes are emitted once per watch.
    #[test]
    fn k8_retry_state_resets_across_unstable_looks_and_wakes() {
        let mut idle = Idle {
            store: PathBuf::from("coord.sqlite"),
            path: PathBuf::from("coord.sqlite"),
            discards: 0,
            stable: None,
            noted_idle: false,
            noted_half: false,
        };
        let mut notes = Vec::new();
        let stable_err = || {
            Err::<Looked<()>, Failed<ReadError>>(Failed {
                error: ReadError::Store(StoreError::Log("corrupt".into())),
                idle: true,
            })
        };

        // Stable E -> Busy -> Stable E must NOT surface on the second E.
        assert!(matches!(
            idle.step(stable_err(), &mut notes),
            Ok(Step::Again)
        ));
        assert!(matches!(
            idle.step(Ok::<Looked<()>, _>(Looked::Busy), &mut notes),
            Ok(Step::Wait)
        ));
        assert!(matches!(
            idle.step(stable_err(), &mut notes),
            Ok(Step::Again)
        ));

        // Stable E -> Discarded -> Stable E must NOT surface on the second E.
        assert!(matches!(
            idle.step(
                Ok::<Looked<()>, _>(Looked::Discarded { sides: false }),
                &mut notes
            ),
            Ok(Step::Again)
        ));
        assert!(matches!(
            idle.step(stable_err(), &mut notes),
            Ok(Step::Again)
        ));

        // Stable E -> HalfPair -> Stable E must NOT surface on the second E.
        assert!(matches!(
            idle.step(Ok::<Looked<()>, _>(Looked::HalfPair("-shm")), &mut notes),
            Ok(Step::Wait)
        ));
        assert!(matches!(
            idle.step(stable_err(), &mut notes),
            Ok(Step::Again)
        ));

        // Now a consecutive second Stable E DOES surface.
        assert!(matches!(
            idle.step(stable_err(), &mut notes),
            Err(ReadError::Store(_))
        ));

        // Discards with sides present NEVER exhaust the no-side counter.
        for _ in 0..5 {
            assert!(matches!(
                idle.step(
                    Ok::<Looked<()>, _>(Looked::Discarded { sides: true }),
                    &mut notes
                ),
                Ok(Step::Again)
            ));
        }

        // No-side discard #1 -> Again; side-present discard resets counter ->
        // next no-side discard is still #1 -> Again; next no-side discard is
        // #2 -> Wait (and resets counter!).
        assert!(matches!(
            idle.step(
                Ok::<Looked<()>, _>(Looked::Discarded { sides: false }),
                &mut notes
            ),
            Ok(Step::Again)
        ));
        assert!(matches!(
            idle.step(
                Ok::<Looked<()>, _>(Looked::Discarded { sides: true }),
                &mut notes
            ),
            Ok(Step::Again)
        ));
        assert!(matches!(
            idle.step(
                Ok::<Looked<()>, _>(Looked::Discarded { sides: false }),
                &mut notes
            ),
            Ok(Step::Again)
        ));
        assert!(matches!(
            idle.step(
                Ok::<Looked<()>, _>(Looked::Discarded { sides: false }),
                &mut notes
            ),
            Ok(Step::Wait)
        ));

        // On the next wake after Wait, the first no-side discard retries
        // immediately (Again), NOT straight back to Wait.
        assert!(matches!(
            idle.step(
                Ok::<Looked<()>, _>(Looked::Discarded { sides: false }),
                &mut notes
            ),
            Ok(Step::Again)
        ));

        // Half-pair note is emitted once per watch even across repeated half pairs.
        assert!(matches!(
            idle.step(Ok::<Looked<()>, _>(Looked::HalfPair("-wal")), &mut notes),
            Ok(Step::Wait)
        ));
        let half_notes = notes
            .iter()
            .filter(|n| n.code == Code::StoreReadWouldCreate && n.severity == Severity::Info)
            .count();
        assert_eq!(half_notes, 1, "{notes:?}");
    }
}
