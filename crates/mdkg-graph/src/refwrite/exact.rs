//! Exact-parent guard for ref-mode commits whose decision depends on the whole
//! graph tree (e.g. `context prune`), refusing silent CAS rebuilds onto a newer
//! tip.

use super::{Error, Result, invalid, text};

/// Commit trailer disabling silent CAS rebuild onto a newer tip.
pub const EXACT_PARENT_TRAILER: &str = "Mdkg-Exact-Parent: true";

/// Extract the commit body from a raw Git commit object and refuse rebuilding
/// when [`EXACT_PARENT_TRAILER`] is present.
pub(super) fn rebuild_message<'a>(raw: &'a [u8], paths: &[String]) -> Result<&'a str> {
    let message = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|i| &raw[i + 2..])
        .ok_or_else(|| invalid("prepared commit has no message"))?;
    let message = text(message)?;
    if message.lines().any(|l| l == EXACT_PARENT_TRAILER) {
        return Err(Error::Stale {
            path: paths.first().cloned().unwrap_or_default(),
        });
    }
    Ok(message)
}
