//! The room-supervisor lease this process holds (P3LEASE), renewed on the
//! events that already renew a running turn's own lease, so no timer of
//! its own ever runs:
//! - before each turn a supervisor admits ([`super::control`]'s admission);
//! - each time a running headless turn renews its agent's turn lease
//!   (`turn.rs`'s `run_agent`, every `renew_every`);
//! - each time an interactive receiver's dispatch renews its turn lease,
//!   before it queues a wake and while the queue runs (`receiver/dispatch.rs`).
//!
//! `agents up` holds it ([`hold`]) once it has taken it; a process holding
//! none renews nothing. A renewal another holder refused loses it for good:
//! every later renewal fails with that refusal, the running turn ends,
//! and the supervisor stops ([`super::stop_requested`]), so this process
//! never drives the room beside the holder that took it.

use std::sync::{Arc, Mutex};

use mdkg_session::RunError;

/// Renews the room-supervisor lease. An error coded `coord.lease_held`
/// means another holder has it now ([`lost_to_another`]).
pub type RoomRenew = Arc<dyn Fn() -> Result<(), RunError> + Send + Sync>;

struct Held {
    renew: RoomRenew,
    lost: Option<RunError>,
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);

fn held() -> std::sync::MutexGuard<'static, Option<Held>> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Holds the room lease that `renew` renews, for this process.
pub fn hold(renew: RoomRenew) {
    *held() = Some(Held { renew, lost: None });
}

/// Holds none any more: the lease is about to be released.
pub fn let_go() {
    *held() = None;
}

/// Whether `e` says another holder has the room.
pub fn lost_to_another(e: &RunError) -> bool {
    e.code == "coord.lease_held"
}

/// The refusal that lost this process the room, once one did.
pub fn lost() -> Option<RunError> {
    held().as_ref().and_then(|h| h.lost.clone())
}

/// Renews the lease, when this process holds one. Once another holder
/// took it, every call fails with that refusal.
pub fn renew() -> Result<(), RunError> {
    let renew = match held().as_ref() {
        None => return Ok(()),
        Some(Held { lost: Some(e), .. }) => return Err(e.clone()),
        Some(h) => h.renew.clone(),
    };
    // Without the lock: a renewal writes the store.
    let result = renew();
    if let Err(e) = &result
        && lost_to_another(e)
        && let Some(h) = held().as_mut()
    {
        h.lost.get_or_insert_with(|| e.clone());
    }
    result
}

/// [`renew`] from a running turn: only a lease another holder took ends
/// the turn. Any other failure is said and tried again at the next
/// renewal, as the lease outlasts several of them.
pub fn renew_running() -> Result<(), RunError> {
    match renew() {
        Err(e) if lost_to_another(&e) => Err(e),
        Err(e) => {
            eprintln!(
                "warning: the room-supervisor lease couldn't be renewed now: {}",
                mdkg_session::digest::terminal_safe(&e.message)
            );
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A held lease renews through its renewer; a refusal by another
    /// holder loses it for good, and a running turn's renewal ends only
    /// then; a process holding none renews nothing.
    #[test]
    fn a_lease_lost_to_another_holder_stays_lost() {
        assert!(renew().is_ok(), "none held");
        let answer = Arc::new(Mutex::new(Ok::<(), RunError>(())));
        let answered = answer.clone();
        hold(Arc::new(move || answered.lock().unwrap().clone()));
        assert!(renew().is_ok());
        *answer.lock().unwrap() = Err(RunError::failure("coord.store_failed", "busy"));
        assert!(renew().is_err());
        assert!(renew_running().is_ok(), "a busy store doesn't end a turn");
        assert!(lost().is_none());
        *answer.lock().unwrap() = Err(RunError::new(
            mdkg_session::error::ErrorKind::Conflict,
            "coord.lease_held",
            "taken",
        ));
        assert!(renew_running().is_err());
        *answer.lock().unwrap() = Ok(());
        assert_eq!(renew().map_err(|e| e.code), Err("coord.lease_held".into()));
        assert!(lost().is_some());
        let_go();
        assert!(renew().is_ok());
    }
}
