//! The graph checkout's tracked changes, read in process
//! ([`mdkg_git::tracked`]) for repair status and the main fast-forward.

use mdkg_git as git;

/// A checkout's tracked changes, read in-process ([`mdkg_git::tracked`],
/// git's exact answer, the kernel's budget); `None` for a layout that read
/// doesn't answer, and git is asked instead (its run is bounded in time).
/// Any other refusal (its budget, a moved checkout) is the caller's to
/// report: it never escapes through git.
pub(super) fn tracked_in_process(
    checkout: &git::Checkout,
) -> Result<Option<git::Tracked>, git::Refusal> {
    #[cfg(test)]
    if ASK_GIT.with(std::cell::Cell::get) {
        return Ok(None);
    }
    match git::tracked(checkout, git::Conversion::Exact, &git::Budget::DEFAULT) {
        Err(git::Refusal::Unanswered { .. }) => Ok(None),
        read => read.map(Some),
    }
}

#[cfg(test)]
thread_local! {
    /// Sends repair status's tracked-change read to git, as before it
    /// moved in-process: the answer the in-process read must equal.
    pub(super) static ASK_GIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
