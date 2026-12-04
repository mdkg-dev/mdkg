//! The store's doorbell, as the operations that wait on it report it.

use mdkg_format::Code;

/// How this process's doorbell waits have ended so far (rings, safety
/// looks, deadlines, stop looks): a host's idle checks read them.
pub use mdkg_coord_sqlite::wake::{Health, RingStats, STOP_LOOK_MS, health, stats};

/// The doorbell itself, for a launcher that waits on the store or rings
/// it (mdkg-run's supervisors, turns and `agents status`/`events`): the
/// waiter and how its waits end, the waits for one mailbox, the rings, and
/// where its sockets are. Defined once, in the store; this is the one place
/// mdkg-api exposes them, so a launcher names them from here (RUNWAKE).
pub use mdkg_coord_sqlite::wake::{
    Note, Nudge, Place, Waited, Waiter, Woke, bound, fallback_poll, place, ring, ring_all,
    ring_mailboxes, wait_for_mailbox, wait_for_mailbox_rung,
};

/// The warning code a waiter's doorbell note is reported with.
pub fn code(note: &Note) -> Code {
    match note {
        Note::Polling(_) => Code::MsgWakePolling,
        Note::Missed => Code::MsgWakeMissed,
    }
}

/// Attach only this operation's send failures, after its commit has returned.
pub(crate) fn report_failures(before: (u64, u64), notes: &mut Vec<mdkg_format::Diagnostic>) {
    let (denied, other) = mdkg_coord_sqlite::wake::ring_failures_here();
    for (count, code, cause) in [
        (denied - before.0, Code::WakeRingDenied, "permission denied"),
        (other - before.1, Code::WakeRingFailed, "send failed"),
    ] {
        if count > 0 {
            notes.push(mdkg_format::Diagnostic::warning(
                code,
                format!("{count} coordinator doorbell notifications missed ({cause})"),
            ));
        }
    }
}
