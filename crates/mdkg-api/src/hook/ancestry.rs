//! Find the launcher turn above a hook or a person-only operation.

use std::path::Path;

use mdkg_session::seam::procs;

/// The deepest ancestors walked for a turn's mark.
const ANCESTORS_MAX: usize = 64;

/// The agent whose launcher turn one of this process's ancestors is in.
/// An ancestor must carry a mark for a live turn of this repository
/// ([`mdkg_session::hooks::live_turn_context`]). A harness can retain
/// that mark even when a push below it runs under `env -i`. If an
/// environment can't be read, keep looking further up the chain.
pub fn ancestor_turn(common: &Path) -> Option<String> {
    walk(common, std::process::id(), procs::parent, |pid| {
        Ok(turn_mark(pid).ok().flatten())
    })
    .ok()
    .flatten()
}

/// Check the caller's ancestors for a live turn. A missing parent, an
/// unreadable environment, or a chain past [`ANCESTORS_MAX`] is an error
/// so person-only actions fail closed. `Ok(None)` means the walk
/// reached the system's first process without finding a live turn.
pub fn ancestor_turn_checked(common: &Path, pid: u32) -> Result<Option<String>, String> {
    walk(common, pid, procs::parent, turn_mark)
}

fn turn_mark(pid: u32) -> Result<Option<String>, String> {
    procs::environment_value(pid, mdkg_ops::caller::TURN_MARK)
}

fn walk(
    common: &Path,
    own: u32,
    parent: impl Fn(u32) -> Option<u32>,
    mark: impl Fn(u32) -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    let parent_of = |pid| parent(pid).ok_or_else(|| format!("process {pid}'s parent is unknown"));
    let mut pid = parent_of(own)?;
    for _ in 0..ANCESTORS_MAX {
        if pid <= 1 {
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
        assert!(walk(common, 50, |_| None, |_| Ok(None)).is_err());
        let known = |pid| {
            [(50, 40), (40, 1)]
                .into_iter()
                .find(|&(p, _)| pid == p)
                .map(|(_, p)| p)
        };
        let unknown = walk(common, 50, |pid| (pid == 50).then_some(40), |_| Ok(None));
        assert!(unknown.unwrap_err().contains("40's parent is unknown"));
        assert_eq!(walk(common, 50, known, |_| Ok(None)), Ok(None));
        assert_eq!(
            walk(common, 50, known, |pid| {
                Err(format!("process {pid}'s environment can't be read"))
            }),
            Err("process 40's environment can't be read".into())
        );
        assert!(walk(common, 199, |pid| Some(pid - 1), |_| Ok(None)).is_err());
    }
}
