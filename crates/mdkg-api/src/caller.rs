//! Resolve the process a call will be made for.

use std::path::Path;

use mdkg_session::error::{CODE_CALLER_UNREADABLE, RunError};

use crate::{Caller, GraphError};

/// Resolve `pid` from the live-turn records of the repository at `root`.
/// An interface with an open graph can pass [`Graph::root`](crate::Graph::root).
/// With no root, discovery starts in the process's working folder. A live
/// turn supplies the caller's mark, actor and worktree. A process outside a
/// turn supplies only its working folder, and no mark or named actor.
///
/// Pass the start token observed when the peer made the request
/// ([`crate::host::started`]). The process must match it before and after
/// resolution. A different, absent or unreadable start is refused with
/// `run.caller_unreadable`, as is an unreadable process table, turn or
/// working folder needed to resolve the caller. Nothing is read from
/// the process's environment.
///
/// [`Graph::call_via`](crate::Graph::call_via) applies the trusted-callers check
/// when the resolved caller is used.
pub fn of_pid(pid: u32, expected_start: &str, root: Option<&Path>) -> Result<Caller, GraphError> {
    with_matching_start(pid, expected_start, crate::host::started, || {
        resolve(pid, root)
    })
}

fn with_matching_start(
    pid: u32,
    expected_start: &str,
    read_start: impl Fn(u32) -> std::io::Result<Option<String>>,
    resolve: impl FnOnce() -> Result<Caller, GraphError>,
) -> Result<Caller, GraphError> {
    let check = || {
        let why = match read_start(pid) {
            Ok(Some(start)) if start == expected_start => return Ok(()),
            Ok(Some(_)) => "the caller's process start time changed",
            Ok(None) => "the caller has exited",
            Err(_) => "the caller's process start time can't be read",
        };
        Err(RunError::failure(
            CODE_CALLER_UNREADABLE,
            format!("--as-caller-pid was refused: {why}; nothing ran"),
        )
        .with_hint("the caller must still run, as this user")
        .into_graph_error())
    };
    check()?;
    let caller = resolve()?;
    check()?;
    Ok(caller)
}

fn resolve(pid: u32, root: Option<&Path>) -> Result<Caller, GraphError> {
    let cwd = mdkg_session::seam::procs::folder(pid);
    let start = root
        .map(|r| std::path::absolute(r).unwrap_or_else(|_| r.to_path_buf()))
        .or_else(|| cwd.clone())
        .ok_or_else(|| {
            RunError::failure(
                CODE_CALLER_UNREADABLE,
                "--as-caller-pid was refused: the caller's working folder can't be read; \
                 nothing ran",
            )
            .with_hint("the caller must still run, as this user")
            .into_graph_error()
        })?;
    let common = mdkg_format::settings::git::discover(&start)
        .map_err(|why| {
            RunError::failure(
                CODE_CALLER_UNREADABLE,
                format!(
                    "--as-caller-pid was refused: the repository's live turns can't be read: \
                     {why}; nothing ran"
                ),
            )
            .into_graph_error()
        })?
        .map(|repo| repo.common);
    let turn = match common {
        Some(common) => mdkg_session::approval::turn_of(&common, pid).map_err(|why| {
            RunError::failure(
                CODE_CALLER_UNREADABLE,
                format!("--as-caller-pid was refused: the caller's turn can't be read: {why}; nothing ran"),
            )
            .with_hint("the caller must still run, as this user, in at most one live turn")
            .into_graph_error()
        })?,
        None => None,
    };
    Ok(match turn {
        Some((mark, turn)) => Caller {
            pid,
            mark: Some(mark.into()),
            actor: Some(turn.actor),
            cwd: Some(turn.cwd),
        },
        None => Caller {
            pid,
            mark: None,
            actor: None,
            cwd: Some(cwd.ok_or_else(|| {
                RunError::failure(
                    CODE_CALLER_UNREADABLE,
                    "--as-caller-pid was refused: the caller's working folder can't be read; \
                     nothing ran",
                )
                .with_hint("the caller must still run, as this user")
                .into_graph_error()
            })?),
        },
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn a_different_start_refuses_the_pid_before_resolution() {
        let result = with_matching_start(
            42,
            "123.000001",
            |pid| {
                assert_eq!(pid, 42);
                Ok(Some("123.000002".into()))
            },
            || panic!("a replacement process must not be resolved"),
        );
        assert_eq!(
            result.unwrap_err().diagnostic.code,
            mdkg_format::Code::RunCallerUnreadable
        );
    }

    #[test]
    fn a_pid_reused_during_resolution_refuses_the_result() {
        let start = Cell::new("123.000001");
        let result = with_matching_start(
            42,
            start.get(),
            |_| Ok(Some(start.get().into())),
            || {
                start.set("123.000002");
                Ok(Caller {
                    pid: 42,
                    mark: None,
                    actor: None,
                    cwd: None,
                })
            },
        );
        assert_eq!(
            result.unwrap_err().diagnostic.code,
            mdkg_format::Code::RunCallerUnreadable
        );
    }
}
