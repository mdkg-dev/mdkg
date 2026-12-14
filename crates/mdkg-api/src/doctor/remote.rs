//! Graph remote and secret-scan diagnostics.

use mdkg_graph::graphref::{self, GraphRef};
use mdkg_graph::sync::{self, Approval};
use std::ffi::OsStr;
use std::path::Path;

/// How a doctor row reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warning,
    Error,
}

/// One doctor row: its level, message and fix.
#[derive(Debug, Clone)]
pub struct Row {
    pub level: Level,
    pub message: String,
    pub hint: Option<String>,
}

fn row(level: Level, message: impl Into<String>, hint: Option<String>) -> Row {
    Row {
        level,
        message: message.into(),
        hint,
    }
}

/// Doctor's `graph.remote` row past the checks doctor makes itself (the
/// remote exists, remoteRef isn't protected): the destination guard, the
/// approval, and the last sync's state. Never approved is a warning, not an
/// error: personal install sets `graph.remote` and nothing is pushed until a
/// person approves, which `doctor --strict` names.
pub fn remote_row(top: &Path, graph: &GraphRef) -> Option<Row> {
    let remote = graph.remote.as_ref()?;
    let bin = mdkg_format::program::BIN;
    // Doctor runs where sync would: the invoking checkout, `top`.
    let (now, base) = match sync::current(top, graph)
        .and_then(|d| sync::net::checkout(&graph.common, top).map(|b| (d, b)))
    {
        Ok(v) => v,
        Err(e) => return Some(row(Level::Error, e.message, None)),
    };
    if let Err(e) = sync::guard::check_remote_ref(
        &graph.common,
        &now.remote,
        &now.remote_ref,
        graph.main_ref.as_deref(),
        &protected(top, graph),
    ) {
        return Some(row(Level::Error, e.message, None));
    }
    if let Err(e) = sync::guard::check_destination(
        &graph.common,
        &base,
        &now.remote,
        &now,
        graph.main_ref.as_deref(),
    ) {
        return Some(row(
            Level::Error,
            e.message,
            Some("point graph.remote at a repository of its own (`git config mdkg.graph.remote <name>`)".into()),
        ));
    }
    match sync::approval(top, graph) {
        Ok(Approval::Approved) => {}
        Ok(Approval::Unapproved) => {
            return Some(row(
                Level::Warning,
                format!(
                    "{} ({}), not approved: nothing is pulled from or pushed to it",
                    remote.name, remote.remote_ref
                ),
                Some(format!(
                    "a person checks the destination and runs `{bin} graph remote approve`"
                )),
            ));
        }
        Ok(Approval::Changed(why)) => {
            return Some(row(
                Level::Error,
                format!(
                    "{}: the destination changed since it was approved ({why})",
                    remote.name
                ),
                Some(format!(
                    "check the remote's URLs, then `{bin} graph remote approve` again"
                )),
            ));
        }
        Err(e) => return Some(row(Level::Error, e.message, None)),
    }
    let state = sync::State::load(&graph.common).unwrap_or_default();
    if let Some(r) = &state.refused {
        // The latch of a push whose outcome is unknown says so; only a
        // recorded refusal names a hook.
        let (message, hint) = if r.code == sync::UNRECORDED {
            (
                format!(
                    "{} ({})",
                    r.shown(),
                    mdkg_format::time::rfc3339_seconds(i128::from(r.time))
                ),
                format!("check the remote's graph ref, then `{bin} graph sync`"),
            )
        } else {
            (
                format!(
                    "a hook refused the last graph push at {}: {}",
                    mdkg_format::time::rfc3339_seconds(i128::from(r.time)),
                    r.shown()
                ),
                format!("fix what the hook refuses, then `{bin} graph sync`"),
            )
        };
        // A deleted remote graph ref is named here too.
        let message = match (state.missing, state.recreate) {
            (true, true) => format!(
                "{message}; {} on {} is deleted, and the next push recreates it",
                remote.remote_ref, remote.name
            ),
            (true, false) => format!(
                "{message}; {} on {} is deleted, and recreating it needs `{bin} graph remote approve`",
                remote.remote_ref, remote.name
            ),
            _ => message,
        };
        return Some(row(Level::Warning, message, Some(hint)));
    }
    // A deleted remote graph ref, whatever the last sync did: a pull-only
    // sync succeeds against it. A later failure of another kind (a push the
    // scan refused) comes first, with the deletion named.
    if state.missing
        && let Some(f) = &state.last_error
        && f.code != "graph.remote_rewritten"
    {
        return Some(row(
            Level::Warning,
            format!(
                "the last sync failed at {} ({}): {}; {} on {} is deleted",
                mdkg_format::time::rfc3339_seconds(i128::from(f.time)),
                f.code,
                f.shown(),
                remote.remote_ref,
                remote.name
            ),
            Some(format!("fix that, then `{bin} graph sync`")),
        ));
    }
    if state.missing && state.recreate {
        return Some(row(
            Level::Warning,
            format!(
                "{} on {} is deleted; approved again, so the next push creates it",
                remote.remote_ref, remote.name
            ),
            Some(format!("`{bin} graph sync` pushes now")),
        ));
    }
    if state.missing {
        return Some(row(
            Level::Warning,
            format!(
                "{} on {} was deleted after this clone accepted a tip: nothing is pushed there",
                remote.remote_ref, remote.name
            ),
            Some(format!(
                "check the remote's graph ref, then `{bin} graph remote approve`"
            )),
        ));
    }
    if let Some(f) = &state.last_error {
        let hint = if f.code == "graph.remote_rewritten" {
            format!("check the remote's graph ref, then `{bin} graph sync --accept-rewrite`")
        } else {
            format!("`{bin} graph sync` retries now")
        };
        return Some(row(
            Level::Warning,
            format!(
                "the last sync failed at {} ({}): {}",
                mdkg_format::time::rfc3339_seconds(i128::from(f.time)),
                f.code,
                f.shown()
            ),
            Some(hint),
        ));
    }
    // A listing that fails (a conflict's merge lost behind a shallow
    // boundary, say) is shown, never read as none.
    let local_tip = tip(graph);
    let open = match sync::conflicts(&graph.common, local_tip.as_deref()) {
        Ok(open) => open,
        Err(e) => {
            return Some(row(
                Level::Warning,
                format!(
                    "the sync conflicts can't be listed ({}): {}",
                    e.code, e.message
                ),
                Some(format!("fix that, then `{bin} graph conflicts`")),
            ));
        }
    };
    if !open.is_empty() {
        return Some(row(
            Level::Warning,
            format!("{} unresolved sync conflict(s)", open.len()),
            Some(format!(
                "`{bin} graph conflicts`, then `{bin} graph resolve <path> --take local|remote`"
            )),
        ));
    }
    // Approval records the destination, independent of sync history: only
    // a finished sync (`last_ok`) is one. A sync that finds no remote graph
    // and pushes none (pull-only, or not allowed to push) finishes without
    // accepting a tip.
    let history = if state.last_ok.is_none() {
        Some("this clone has no recorded sync yet")
    } else if state.accepted.is_none() {
        Some("the last sync found no graph on the remote")
    } else {
        None
    };
    if let Some(history) = history {
        return Some(row(
            Level::Warning,
            format!(
                "{} ({}), approved; {history}",
                remote.name, remote.remote_ref
            ),
            Some(format!(
                "`{bin} graph sync`, or let `agents up` sync on its timers"
            )),
        ));
    }
    if let (Some(t), Some(a)) = (local_tip, &state.accepted) {
        // In process where the history reads answer; git counts only for
        // a layout they leave to it (grafts, a shallow clone, reftable).
        let count = |range: &str| {
            match mdkg_git::history::read(&graph.common, &["rev-list", "--end-of-options", range]) {
                Ok(Some(out)) if out.success() => {
                    return out
                        .stdout
                        .split(|b| *b == b'\n')
                        .filter(|l| !l.is_empty())
                        .count() as u64;
                }
                Ok(Some(_)) => return 0,
                Ok(None) | Err(_) => {}
            }
            mdkg_git::common_command(&graph.common)
                .args(["rev-list", "--count", range])
                .run(None)
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
                .unwrap_or(0)
        };
        let (ahead, behind) = (count(&format!("{a}..{t}")), count(&format!("{t}..{a}")));
        if ahead > 0 || behind > 0 {
            return Some(row(
                Level::Warning,
                format!(
                    "{} ({}), approved; {ahead} local graph commit(s) not pushed, {behind} not pulled",
                    remote.name, remote.remote_ref
                ),
                Some(format!(
                    "`{bin} graph sync`, or let `agents up` sync on its timers"
                )),
            ));
        }
    }
    Some(row(
        Level::Ok,
        format!("{} ({}), approved", remote.name, remote.remote_ref),
        None,
    ))
}

/// Doctor's `graph.secret_scan` row: pushes need the scanner, which runs
/// `git`.
pub fn secret_scan_row(graph: &GraphRef, path: Option<&OsStr>) -> Option<Row> {
    graph.remote.as_ref()?;
    let ok = std::process::Command::new("git")
        .arg("--version")
        .env("PATH", path.unwrap_or(OsStr::new("/usr/bin:/bin")))
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    Some(if ok {
        row(
            Level::Ok,
            "built in (secret.scan); graph pushes are scanned",
            None,
        )
    } else {
        row(
            Level::Warning,
            "the secret scanner can't run git, so graph pushes are refused",
            Some("put git on PATH".into()),
        )
    })
}

/// The protected branch names sync's destination guard refuses as
/// `remoteRef`: `main`, `master`, `mainRef`'s, every committed agent
/// definition's `protect` list, and GitHub's protection cache.
pub fn protected(top: &Path, graph: &GraphRef) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(authority) = graphref::authority(top) {
        for def in authority.definitions.values() {
            if let Some(list) = def.value.get("protect").and_then(|v| v.as_array()) {
                names.extend(list.iter().filter_map(|v| v.as_str()).map(str::to_owned));
            }
        }
    }
    names.extend(mdkg_session::hooks::github_protected(&graph.common));
    mdkg_session::branch::protected_refs(
        &mdkg_session::branch::ProtectedRefs {
            main_ref: graph.main_ref.as_deref(),
            ..Default::default()
        },
        &names,
    )
}

/// The commit the graph ref names, as `git --git-dir <common> rev-parse
/// --verify --quiet <ref>^{commit}` answers, in the common folder's ref
/// context: read in process ([`mdkg_git::history::read`]), and by git only
/// for a layout that read leaves to it (grafts, a shallow clone, reftable).
pub fn tip(graph: &GraphRef) -> Option<String> {
    ref_commit(&graph.common, &graph.name)
}

/// [`tip`] for the ref `name` of the repository whose common folder is
/// `common`.
fn ref_commit(common: &Path, name: &str) -> Option<String> {
    let spec = format!("{name}^{{commit}}");
    let args = ["rev-parse", "--verify", "--quiet", spec.as_str()];
    let out = match mdkg_git::history::read(common, &args) {
        Ok(Some(out)) => out,
        Ok(None) | Err(_) => {
            let out = mdkg_git::common_command(common).args(args).run(None).ok()?;
            mdkg_git::history::Output {
                code: out.status.code().unwrap_or(-1),
                stdout: out.stdout,
            }
        }
    };
    out.success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The graph tip is read in the common folder's ref context, as
    /// `git --git-dir <common> rev-parse` reads it: a worktree-private ref
    /// gives the main worktree's commit whichever worktree asks, and the read
    /// starts no git.
    #[test]
    fn the_tip_is_read_in_the_common_folders_ref_context() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-remote-tip-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |at: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(at)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Doctor Test")
                .env("GIT_AUTHOR_EMAIL", "doctor@example.invalid")
                .env("GIT_COMMITTER_NAME", "Doctor Test")
                .env("GIT_COMMITTER_EMAIL", "doctor@example.invalid")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        crate::test_git::init(&dir, "main");
        git(&dir, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
        let one = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["commit", "--quiet", "--allow-empty", "-m", "two"]);
        let two = git(&dir, &["rev-parse", "HEAD"]);
        let wt = dir.with_extension("wt");
        git(
            &dir,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                wt.to_str().unwrap(),
            ],
        );
        git(&dir, &["update-ref", "refs/worktree/graph", &one]);
        git(&wt, &["update-ref", "refs/worktree/graph", &two]);
        let common = dir.join(".git");
        let expected = git(
            &dir,
            &[
                "--git-dir",
                common.to_str().unwrap(),
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/worktree/graph^{commit}",
            ],
        );
        assert_eq!(expected, one);
        let runs = mdkg_git::git_runs();
        assert_eq!(ref_commit(&common, "refs/worktree/graph"), Some(one));
        assert_eq!(
            ref_commit(&common, "refs/heads/main").as_deref(),
            Some(two.as_str())
        );
        assert_eq!(ref_commit(&common, "refs/heads/gone"), None);
        assert_eq!(mdkg_git::git_runs(), runs, "the tip read started git");
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&dir).ok();
    }
}
