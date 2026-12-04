//! Find the launcher turn above a hook or a person-only operation.

use std::path::Path;

use mdkg_session::seam::procs;

/// The deepest ancestors walked for a turn's mark.
const ANCESTORS_MAX: usize = 64;

/// The agent whose launcher turn one of this process's ancestors is in.
/// An ancestor must carry a mark for a live turn of this repository
/// ([`mdkg_session::hooks::live_turn_context`]). A harness can retain
/// that mark even when a push below it runs under `env -i`. If an
/// environment, or whether a process is the user manager, can't be read,
/// keep looking further up the chain.
pub fn ancestor_turn(common: &Path) -> Option<String> {
    walk(
        common,
        std::process::id(),
        procs::parent,
        |pid| Ok(procs::user_manager(pid).unwrap_or(false)),
        |pid| Ok(turn_mark(pid).ok().flatten()),
    )
    .ok()
    .flatten()
}

/// Check the caller's ancestors for a live turn. A missing parent, an
/// unreadable environment, a failed read of whether one is the user
/// manager, or a chain past [`ANCESTORS_MAX`] is an error
/// so person-only actions fail closed. `Ok(None)` means the walk
/// reached the system's first process, or this user's own systemd user
/// manager ([`procs::user_manager`], which can't be a turn), without
/// finding a live turn.
pub fn ancestor_turn_checked(common: &Path, pid: u32) -> Result<Option<String>, String> {
    walk(common, pid, procs::parent, procs::user_manager, turn_mark)
}

fn turn_mark(pid: u32) -> Result<Option<String>, String> {
    procs::environment_value(pid, mdkg_ops::caller::TURN_MARK)
}

fn walk(
    common: &Path,
    own: u32,
    parent: impl Fn(u32) -> Option<u32>,
    user_manager: impl Fn(u32) -> Result<bool, String>,
    mark: impl Fn(u32) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    let parent_of = |pid| parent(pid).ok_or_else(|| format!("process {pid}'s parent is unknown"));
    let mut pid = parent_of(own)?;
    for _ in 0..ANCESTORS_MAX {
        // The user manager's parent is pid 1, so the walk ends there
        // either way; stopping at it skips only the manager's own
        // environment, which the kernel may not show (the reasons are on
        // `procs::user_manager`).
        if pid <= 1 || user_manager(pid)? {
            return Ok(None);
        }
        let turn = mark(pid)?
            .filter(|m| !m.is_empty())
            .and_then(|m| mdkg_session::hooks::live_turn_context(common, &m));
        if let Some(turn) = turn {
            return Ok(Some(turn.actor));
        }
        pid = parent_of(pid)?;
    }
    Err(format!(
        "the process chain is deeper than {ANCESTORS_MAX} processes"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_only_check_counts_an_unreadable_chain_as_inside_a_turn() {
        let common = Path::new("/nonexistent-common");
        let none = |_| Ok(false);
        assert!(walk(common, 50, |_| None, none, |_| Ok(None)).is_err());
        let known = |pid| {
            [(50, 40), (40, 1)]
                .into_iter()
                .find(|&(p, _)| pid == p)
                .map(|(_, p)| p)
        };
        let unknown = walk(
            common,
            50,
            |pid| (pid == 50).then_some(40),
            none,
            |_| Ok(None),
        );
        assert!(unknown.unwrap_err().contains("40's parent is unknown"));
        assert_eq!(walk(common, 50, known, none, |_| Ok(None)), Ok(None));
        assert_eq!(
            walk(common, 50, known, none, unreadable),
            Err("process 40's environment can't be read".into())
        );
        assert!(walk(common, 199, |pid| Some(pid - 1), none, |_| Ok(None)).is_err());
    }

    fn unreadable(pid: u32) -> Result<Option<String>, String> {
        Err(format!("process {pid}'s environment can't be read"))
    }

    /// A service's chain: the caller 60, the unit's processes 50 and 40,
    /// the user manager 30, then pid 1.
    fn service_chain(pid: u32) -> Option<u32> {
        [(60, 50), (50, 40), (40, 30), (30, 1)]
            .into_iter()
            .find(|&(p, _)| pid == p)
            .map(|(_, p)| p)
    }

    #[test]
    fn a_person_only_walk_stops_at_the_user_manager_and_nowhere_else() {
        let common = Path::new("/nonexistent-common");
        let manager = |pid| Ok(pid == 30);
        let only_30_unreadable = |pid| {
            if pid == 30 { unreadable(pid) } else { Ok(None) }
        };
        // The manager's environment can't be read; the walk stops at it.
        assert_eq!(
            walk(common, 60, service_chain, manager, only_30_unreadable),
            Ok(None)
        );
        // Not the manager (any of its three inputs failed): today's refusal.
        assert_eq!(
            walk(common, 60, service_chain, |_| Ok(false), only_30_unreadable),
            Err("process 30's environment can't be read".into())
        );
        // N2: an unreadable process below the manager still refuses.
        let only_40_unreadable = |pid| {
            if pid == 40 { unreadable(pid) } else { Ok(None) }
        };
        assert_eq!(
            walk(common, 60, service_chain, manager, only_40_unreadable),
            Err("process 40's environment can't be read".into())
        );
        // Every process below the manager is read, and the manager isn't.
        let read = std::cell::RefCell::new(Vec::new());
        let reads = |pid| {
            read.borrow_mut().push(pid);
            Ok(None)
        };
        assert_eq!(walk(common, 60, service_chain, manager, reads), Ok(None));
        assert_eq!(read.into_inner(), vec![50, 40]);
    }

    #[test]
    fn a_person_only_walk_refuses_when_the_top_cant_be_identified() {
        // F1: 30, a child of pid 1, has a readable environment with no
        // mark, but whether it's the user manager can't be read (its
        // cgroup read failed): the checked walk refuses rather than read
        // past it to pid 1.
        let common = Path::new("/nonexistent-common");
        let unidentified = |pid| {
            if pid == 30 {
                Err(format!("process {pid}'s cgroup can't be read"))
            } else {
                Ok(false)
            }
        };
        assert_eq!(
            walk(common, 60, service_chain, unidentified, |_| Ok(None)),
            Err("process 30's cgroup can't be read".into())
        );
    }
}
