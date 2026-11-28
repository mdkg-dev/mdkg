//! `agents stop --drain` (API v1 A18): a request, from outside, that an
//! agent's supervisor stop admitting its turns. The command writes
//! `<run dir>/stop/<agent>.json` for the supervisor it names, then rings
//! the store's doorbell ([`ring`]): the request is persisted first, so a
//! stopper that dies before the ring loses nothing, and the supervisor's
//! next look (at the latest its safety look) still finds it. A ring wakes
//! the supervisor's waits at once; it lets a turn in flight finish,
//! finishes the agent's watch, deletes the request and marks the agent
//! stopped. A request naming a supervisor that died first is honoured by
//! the next `agents up` for the agent (DECISION 1, 2026-11-13): it takes
//! the request over and drains the agent before any turn, and the
//! `agents up` after that starts it.
//!
//! `agents stop --now` writes the same request with mode `now`: the turn in
//! flight is interrupted ([`now_requested`], read by the turn's wait),
//! SIGINT to its harness and SIGTERM to the harness's process group after
//! a grace period, then the agent drains as above. A build that knows only
//! `drain` reads a `now` request as a drain.

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use mdkg_session::RunError;
use mdkg_session::state;

pub const SCHEMA: &str = "mdkg.run.stop.v1";
const CAP: u64 = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub schema: String,
    /// `drain`, or `now` ([`NOW`]): interrupt the turn in flight first.
    pub mode: String,
    pub requested_by: String,
    pub requested_at: String,
    pub supervisor_id: String,
}

/// The mode that interrupts the turn in flight (`agents stop --now`).
pub const NOW: &str = "now";

impl Request {
    pub fn drain(requested_by: &str, requested_at: String, supervisor_id: &str) -> Self {
        Self {
            schema: SCHEMA.into(),
            mode: "drain".into(),
            requested_by: requested_by.into(),
            requested_at,
            supervisor_id: supervisor_id.into(),
        }
    }

    /// A drain that first interrupts the turn in flight.
    pub fn now(requested_by: &str, requested_at: String, supervisor_id: &str) -> Self {
        Self {
            mode: NOW.into(),
            ..Self::drain(requested_by, requested_at, supervisor_id)
        }
    }

    pub fn is_now(&self) -> bool {
        self.mode == NOW
    }
}

fn path(dir: &Path, agent: &str) -> PathBuf {
    dir.join(format!("{}.json", state::file_name(agent)))
}

/// Writes the request atomically, then rings ([`ring`]). A request
/// already there for the same supervisor is kept as it is, so asking twice
/// changes nothing but the ring, which a stopper that died before ringing
/// may have missed; one for another supervisor is replaced, and so is a
/// drain that a `now` request upgrades (never the other way).
pub fn write(run_dir: &Path, agent: &str, request: &Request) -> Result<(), RunError> {
    state::check_name(agent)?;
    let dir = super::files::folder(run_dir, "stop", true)?
        .ok_or_else(|| RunError::failure("io.write_failed", "the store's folder is missing"))?;
    if read(run_dir, agent)?.is_none_or(|r| {
        r.supervisor_id != request.supervisor_id || (request.is_now() && !r.is_now())
    }) {
        let bytes = serde_json::to_vec(request)
            .map_err(|e| RunError::failure("io.write_failed", e.to_string()))?;
        super::files::replace(&path(&dir, agent), &bytes)
            .map_err(|e| RunError::io("can't write the stop request", e))?;
    }
    ring(run_dir, [agent]);
    Ok(())
}

/// Rings the doorbell of the store beside `run_dir` for `agents`: the
/// waits a supervisor arms for each of them, which read their stop then,
/// and the watchers. They are rung before any other waiter of the store,
/// so however many wait there, the store's cap on one ring never leaves
/// them out. Only after what the ring announces is persisted. Never fails
/// and never blocks; with no doorbell there (nobody waits), it rings
/// nobody.
pub fn ring<S: AsRef<str>>(run_dir: &Path, agents: impl IntoIterator<Item = S>) {
    if let Some(store) = store_beside(run_dir) {
        mdkg_api::wake::ring_mailboxes(&store, agents);
    }
}

/// The store whose run folder is `run_dir` (`<common>/mdkg/run` beside
/// `<common>/mdkg/coord.sqlite`, [`state::run_dir`]).
pub(crate) fn store_beside(run_dir: &Path) -> Option<PathBuf> {
    let common = run_dir.parent()?.parent()?;
    Some(mdkg_api::store::store_in(common))
}

/// The agent's stop request, if there is one.
pub fn read(run_dir: &Path, agent: &str) -> Result<Option<Request>, RunError> {
    state::check_name(agent)?;
    let Some(dir) = super::files::folder(run_dir, "stop", false)? else {
        return Ok(None);
    };
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(super::files::flags())
        .open(path(&dir, agent))
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(RunError::io("can't open the stop request", e)),
    };
    let m = file
        .metadata()
        .map_err(|e| RunError::io("can't inspect the stop request", e))?;
    if !m.is_file()
        || m.len() > CAP
        || m.uid() != rustix::process::geteuid().as_raw()
        || m.mode() & 0o022 != 0
    {
        return Err(RunError::failure(
            "io.read_failed",
            "the stop request isn't an owned, protected regular file",
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(CAP + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| RunError::io("can't read the stop request", e))?;
    let request: Request = serde_json::from_slice(&bytes)
        .map_err(|_| RunError::failure("io.read_failed", "invalid stop request"))?;
    if request.schema != SCHEMA {
        return Err(RunError::failure(
            "io.read_failed",
            "unknown stop request schema",
        ));
    }
    Ok(Some(request))
}

/// Whether `supervisor_id` has a drain request for `agent`. An unreadable
/// request counts as none: the supervisor keeps running, and `agents
/// status` names the problem.
pub fn requested(run_dir: &Path, agent: &str, supervisor_id: &str) -> bool {
    read(run_dir, agent).is_ok_and(|r| r.is_some_and(|r| r.supervisor_id == supervisor_id))
}

/// Whether `supervisor_id` has a `now` request for `agent`: its turn in
/// flight is to be interrupted.
pub fn now_requested(run_dir: &Path, agent: &str, supervisor_id: &str) -> bool {
    read(run_dir, agent)
        .is_ok_and(|r| r.is_some_and(|r| r.supervisor_id == supervisor_id && r.is_now()))
}

/// Removes the agent's request, returning it. Removing none is fine.
pub fn remove(run_dir: &Path, agent: &str) -> Result<Option<Request>, RunError> {
    let found = read(run_dir, agent).ok().flatten();
    let Some(dir) = super::files::folder(run_dir, "stop", false)? else {
        return Ok(None);
    };
    match fs::remove_file(path(&dir, agent)) {
        Ok(()) => Ok(found),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RunError::io("can't remove the stop request", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_round_trips_is_kept_when_repeated_and_removed_once() {
        let scratch = super::super::files::Scratch::new("supervise-stop");
        let run = scratch.run_dir();
        assert_eq!(read(&run, "alice").unwrap(), None);
        assert!(!requested(&run, "alice", "s1"));
        let first = Request::drain("peer", "2026-10-30T12:00:00.000Z".into(), "s1");
        write(&run, "alice", &first).unwrap();
        // Asking again keeps the first request's time.
        let again = Request::drain("peer", "2026-10-30T12:01:00.000Z".into(), "s1");
        write(&run, "alice", &again).unwrap();
        assert_eq!(read(&run, "alice").unwrap(), Some(first.clone()));
        assert!(requested(&run, "alice", "s1"));
        assert!(!requested(&run, "alice", "s2"));
        assert!(!requested(&run, "bob", "s1"));
        // Another supervisor's replaces it.
        let other = Request::drain("peer", "2026-10-30T12:02:00.000Z".into(), "s2");
        write(&run, "alice", &other).unwrap();
        assert_eq!(read(&run, "alice").unwrap(), Some(other.clone()));
        assert_eq!(remove(&run, "alice").unwrap(), Some(other));
        assert_eq!(remove(&run, "alice").unwrap(), None);
        assert!(read(&run, "../alice").is_err());
    }

    /// `now` upgrades a drain for the same supervisor, a later drain
    /// doesn't downgrade it, and either mode drains.
    #[test]
    fn a_now_request_upgrades_a_drain_and_is_never_downgraded() {
        let scratch = super::super::files::Scratch::new("supervise-stop-now");
        let run = scratch.run_dir();
        let drain = Request::drain("peer", "2026-11-14T12:00:00.000Z".into(), "s1");
        write(&run, "alice", &drain).unwrap();
        assert!(requested(&run, "alice", "s1"));
        assert!(!now_requested(&run, "alice", "s1"));
        let now = Request::now("peer", "2026-11-14T12:01:00.000Z".into(), "s1");
        write(&run, "alice", &now).unwrap();
        assert_eq!(read(&run, "alice").unwrap(), Some(now.clone()));
        assert!(requested(&run, "alice", "s1"));
        assert!(now_requested(&run, "alice", "s1"));
        assert!(!now_requested(&run, "alice", "s2"));
        write(&run, "alice", &drain).unwrap();
        assert_eq!(read(&run, "alice").unwrap(), Some(now));
        assert!(now_requested(&run, "alice", "s1"));
    }

    /// The request is on disk before the ring, and a repeat rings again,
    /// so a waiter on the store wakes at once and reads it.
    #[test]
    fn a_write_persists_then_rings_the_stores_waiters() {
        use mdkg_api::wake::{Waiter, Woke};
        use std::time::{Duration, Instant};
        let scratch = super::super::files::Scratch::new("supervise-stop-ring");
        let run = scratch.run_dir();
        let store = store_beside(&run).unwrap();
        assert_eq!(store, run.parent().unwrap().join("coord.sqlite"));
        let request = Request::drain("launcher", "2026-11-13T12:00:00.000Z".into(), "s1");
        for _ in 0..2 {
            let mut waiter = Waiter::arm_for(&store, Some("alice"));
            if waiter.polls() {
                // No doorbell here (a sandbox): nothing to ring.
                return;
            }
            let wrote = std::thread::scope(|s| {
                let writer = s.spawn(|| {
                    std::thread::sleep(Duration::from_millis(100));
                    write(&run, "alice", &request).unwrap();
                });
                let started = Instant::now();
                let woke = waiter.wait(started + Duration::from_secs(20), None);
                writer.join().unwrap();
                (woke, started.elapsed())
            });
            assert_eq!(wrote.0, Woke::Rung);
            assert!(wrote.1 < Duration::from_secs(5), "{:?}", wrote.1);
            assert!(requested(&run, "alice", "s1"));
        }
    }
}
