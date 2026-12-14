//! The graph checkout's own writes, in checkout mode (the clone keeps its
//! graph in a registered graph checkout, not on a graph ref):
//!
//! - `graph.commit` commits exactly the named files of the graph checkout,
//!   under the graph writer's lock, in-process ([`mdkg_git::commit`]);
//! - `graph.checkout_sync` keeps main and the graph checkout's branch on
//!   one line of history ([`mdkg_session::install::worktree::sync_checkout`]).
//!
//! Both are host operations: the CLI, MCP and an in-process host reach
//! them, and `serve` never routes them.

use std::io;
use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_git::commit::{Named, Op, Request, Stopped};
use mdkg_graph::GraphError;
use mdkg_session::install::worktree::{self, CheckoutSync};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Call, Report};

/// `graph commit`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommitRequest {
    /// The files to commit, relative to the graph checkout, each under
    /// `.mdkg/`. A file that's gone is committed as deleted.
    pub paths: Vec<String>,
    /// The commit message.
    pub message: String,
}

/// `graph commit`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CommitData {
    /// The graph checkout committed in.
    pub checkout: String,
    /// The branch committed on, as its full name.
    pub branch: String,
    /// The commit made; null when the named files already matched it.
    pub commit: Option<String>,
    /// The commit the branch named before.
    pub parent: String,
    /// The files named, as given.
    pub paths: Vec<String>,
}

/// `graph sync-checkout`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckoutSyncRequest {
    /// Move main only by files under `.mdkg/`: when any file main would
    /// gain is elsewhere, refuse (`graph.checkout_outside_mdkg`, naming
    /// them) and change nothing. Checked under the graph writer's lock,
    /// with the move.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub only_mdkg: bool,
}

/// `graph sync-checkout`'s result. Commits are full ids.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CheckoutSyncData {
    /// The graph checkout.
    pub checkout: String,
    /// `in_step` (nothing to do), `graph_forwarded` (the graph branch
    /// fast-forwarded to main), `main_forwarded` (main fast-forwarded to
    /// the graph branch) or `merged` (main merged into the graph branch,
    /// no file changed on both sides, then main fast-forwarded to the
    /// merge).
    pub outcome: String,
    /// Main's full ref name.
    pub main_ref: String,
    /// Main before, and after.
    pub main_before: String,
    pub main: String,
    /// The graph branch before, and after.
    pub graph_before: String,
    pub graph: String,
    /// The merge commit, for `merged`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
}

/// The `graph.commit` operation: commits exactly the files `paths` of
/// the graph checkout, under the graph writer's lock. The checkout may
/// hold tracked changes only to those files (`graph.checkout_dirty`
/// names any other); untracked files are left alone. A path outside
/// `.mdkg/`, or a folder, is refused before anything is read. In-process
/// on a plain layout: only the committer identity is read by one `git
/// var`, once a process, as every graph writer reads it. A layout the
/// in-process commit doesn't write is refused
/// (`graph.commit_unsupported`), never committed through git.
pub(crate) fn commit(call: &Call, req: &CommitRequest) -> Report<CommitData> {
    crate::op::done(commit_in(call.top(), req).map(|d| (d, Vec::new())))
}

fn commit_in(top: &Path, req: &CommitRequest) -> Result<CommitData, GraphError> {
    let message = cleaned(&req.message)?;
    let graph = graph_checkout(top)?;
    let named = named_paths(&graph, &req.paths)?;
    let _guard =
        worktree::lock_graph_for_commit(&graph, &named).map_err(|e| e.into_graph_error())?;
    let ident = mdkg_graph::refwrite::identity::commit_identity(&graph)
        .map_err(|e| crate::leases::graph::graph_error(e.code(), e.to_string()))?;
    commit_files(&graph, &req.paths, &named, message, &ident)
}

/// Publish one new checkpoint. The caller holds the checkout's writer
/// guard across node creation and this commit when a checkout is registered.
pub(crate) fn commit_checkpoint(
    graph: &Path,
    path: &str,
    id: &str,
    config: &mdkg_git::plumbing::ident::CommitConfig,
) -> Result<(), GraphError> {
    let paths = [path.to_owned()];
    let named = named_paths(graph, &paths)?;
    commit_files(
        graph,
        &paths,
        &named,
        format!("mdkg: orchestrator handover {id}"),
        &checkpoint_identity(graph, config)?,
    )
    .map(drop)
}

/// The identity [`commit_checkpoint`] commits as, so a handover can refuse
/// before writing anything. The caller's `GIT_COMMITTER_NAME` and
/// `GIT_COMMITTER_EMAIL`, then its configuration files, supply it.
pub(crate) fn checkpoint_identity(
    graph: &Path,
    config: &mdkg_git::plumbing::ident::CommitConfig,
) -> Result<mdkg_git::plumbing::Ident, GraphError> {
    mdkg_git::plumbing::ident::configured(graph, config)
        .map_err(|e| crate::leases::graph::graph_error("graph.identity_unset", e.to_string()))
}

fn commit_files(
    graph: &Path,
    paths: &[String],
    named: &[PathBuf],
    message: String,
    ident: &mdkg_git::plumbing::Ident,
) -> Result<CommitData, GraphError> {
    let checkout = graph.display().to_string();
    if crate::credentials::looks_secret(&message) {
        return Err(secret_refusal("the commit message"));
    }
    // The secret scan git's hooks run, on what's committed: each line a
    // named file adds to HEAD's copy. The in-process commit runs no hook.
    let mut refusal = None;
    let made = commit_named(graph, named, &message, ident, &mut |seen| {
        if let Some(data) = seen.data {
            if added_lines_look_secret(data, seen.head) {
                refusal = Some(secret_refusal(&seen.path.display().to_string()));
            } else if Some(data) != seen.head
                && seen.mode != Some(mdkg_git::commit::FileMode::Symlink)
            {
                refusal = check_committed_task(graph, seen.path, data).err();
            }
            if refusal.is_some() {
                return Err(io::Error::other("named file refused"));
            }
        }
        Ok(())
    });
    if let Some(error) = refusal {
        return Err(error);
    }
    let made = match made {
        Ok(made) => made,
        Err(Stopped::Refused(e) | Stopped::Failed(e)) => {
            return Err(GraphError::failure(Code::IoGitFailed, e.to_string()));
        }
        // A failed swap left unsettled: nothing was committed for sure.
        Err(Stopped::Unsettled(left)) => {
            return Err(GraphError::failure(Code::IoGitFailed, left.to_string()));
        }
        // The graph writer is a host: it refuses what the kernel's commit
        // doesn't write, and never hands it to git.
        Err(Stopped::Unsupported(why)) => {
            return Err(GraphError::conflict(
                Code::GraphCommitUnsupported,
                format!(
                    "the graph checkout can't be committed in process: {why}; nothing was committed"
                ),
            )
            .with_hint("Commit these files in the graph checkout with git yourself."));
        }
    };
    Ok(CommitData {
        checkout,
        branch: made.branch,
        commit: made.commit,
        parent: made.parent,
        paths: paths.to_vec(),
    })
}

/// A raw graph commit may carry a hand-edited task. Only lint real node
/// documents: templates, skills and other Markdown may also have frontmatter.
fn check_committed_task(graph: &Path, path: &Path, data: &[u8]) -> Result<(), GraphError> {
    let Some(rel) = path.strip_prefix(".mdkg").ok().and_then(Path::to_str) else {
        return Ok(());
    };
    if !mdkg_graph::discovery::is_node_document(rel, u64::MAX) {
        return Ok(());
    }
    let path = path.to_string_lossy();
    let text = String::from_utf8_lossy(data);
    let Ok(parsed) = mdkg_format::frontmatter::parse_with(
        &text,
        &path,
        mdkg_format::frontmatter::Lexical::Ascii,
    ) else {
        return Ok(());
    };
    if parsed
        .frontmatter
        .get("type")
        .and_then(mdkg_format::Value::as_str)
        == Some("task")
    {
        let config = mdkg_graph::config::load(graph)?;
        if config.format == mdkg_format::node::FormatVersion::V07
            && mdkg_graph::discovery::is_node_document(rel, config.limits.max_depth)
        {
            mdkg_graph::validate::check_task_fields(
                &parsed.frontmatter,
                &parsed.body,
                &text,
                &path,
            )?;
        }
    }
    Ok(())
}

/// The in-process commit of the named graph files at the head the graph
/// checkout is on now, read under the graph writer's lock: each a write,
/// or a delete when it's gone from the checkout (`CommitRequest::paths`).
/// No byte limit: a graph commit reads what it names, as git does.
fn commit_named(
    graph: &Path,
    named: &[PathBuf],
    message: &str,
    ident: &mdkg_git::plumbing::Ident,
    check: &mut mdkg_git::commit::Check<'_>,
) -> Result<mdkg_git::commit::Committed, Stopped> {
    let expected = mdkg_git::commit::expected_head(graph)?;
    let named: Vec<Named> = named
        .iter()
        .map(|path| Named {
            path: path.clone(),
            op: match std::fs::symlink_metadata(graph.join(path)) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    Op::Delete
                }
                _ => Op::Write,
            },
        })
        .collect();
    let request = Request {
        expected: &expected,
        named: &named,
        message,
        ident,
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    mdkg_git::commit::commit_at(graph, &request, check, &mut |_| Ok(()))
}

/// Whether a line of `data` that `head` (HEAD's copy, when there is one)
/// doesn't hold looks like a credential, read as the secret scan git's
/// hooks run reads a commit's added lines (`credentials::looks_secret` on
/// each line). What matched is never kept or shown.
fn added_lines_look_secret(data: &[u8], head: Option<&[u8]>) -> bool {
    let old: std::collections::HashSet<&[u8]> = head
        .map(|h| h.split(|b| *b == b'\n').collect())
        .unwrap_or_default();
    data.split(|b| *b == b'\n')
        .filter(|line| !old.contains(line))
        .any(|line| crate::credentials::looks_secret(&String::from_utf8_lossy(line)))
}

/// The refusal of a commit whose file or message `what` looks like it
/// holds a credential, naming where, never what.
fn secret_refusal(what: &str) -> GraphError {
    GraphError::conflict(
        Code::GraphCommitSecret,
        format!("{what} looks like it holds a credential; nothing was committed"),
    )
    .with_hint("Take the credential out, and keep it in a secret store, never in the graph.")
}

/// The commit message as git keeps a message given on its command line:
/// trailing spaces cut from each line, blank lines at either end dropped
/// and runs of them made one, ending in a newline. An empty one is
/// refused, as git refuses it.
fn cleaned(message: &str) -> Result<String, GraphError> {
    let mut lines: Vec<&str> = Vec::new();
    for line in message.lines().map(str::trim_end) {
        if line.is_empty() && lines.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        lines.push(line);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "the commit message is empty",
        ));
    }
    Ok(format!("{}\n", lines.join("\n")))
}

/// The registered graph checkout of the repository `top` is in. Refused
/// in ref mode, where there's none to commit in or sync, and when no
/// graph checkout is registered.
fn graph_checkout(top: &Path) -> Result<PathBuf, GraphError> {
    if crate::config::ref_mode_root(top)?.is_some() {
        return Err(GraphError::usage(
            Code::GraphRefMode,
            "this clone keeps its graph on a graph ref: there's no graph checkout",
        )
        .with_hint(format!(
            "In ref mode, `{} node save` commits a node's file to the graph ref.",
            mdkg_format::program::BIN
        )));
    }
    let registered = worktree::registered_graph_checkout(top).map_err(|e| e.into_graph_error())?;
    let Some(graph) = registered else {
        return Err(GraphError::usage(
            Code::GraphCheckoutMissing,
            "this clone registers no graph checkout",
        )
        .with_hint(format!(
            "`{} install` sets one up; without one, commit in the checkout with git.",
            mdkg_format::program::BIN
        )));
    };
    std::fs::canonicalize(&graph)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, format!("{}: {e}", graph.display())))
}

/// The named paths, each a plain relative path under `.mdkg/` naming a
/// file (or a file that's gone), as paths relative to `graph`. A path
/// outside `.mdkg/`, one with `.` or `..`, an absolute one and a folder
/// are refused.
fn named_paths(graph: &Path, paths: &[String]) -> Result<Vec<PathBuf>, GraphError> {
    if paths.is_empty() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "name at least one file to commit",
        ));
    }
    let invalid = |path: &str, why: &str| {
        GraphError::usage(Code::GraphWriteInvalid, format!("{path:?} {why}"))
    };
    let ignore_case = ignores_case(graph);
    let mut named = Vec::new();
    for given in paths {
        if given.ends_with('/') {
            return Err(invalid(given, "names a folder").with_hint("Name its files."));
        }
        // Read as written, segment by segment: `Path::components` would
        // drop an inner `.` and a doubled `/`, and the commit names the
        // path as given.
        let segments: Vec<&str> = given.split('/').collect();
        if segments.first() != Some(&".mdkg") {
            return Err(invalid(
                given,
                "is outside .mdkg/: a graph commit commits only graph files",
            ));
        }
        if segments.len() < 2
            || segments[1..]
                .iter()
                .any(|s| s.is_empty() || *s == "." || *s == "..")
        {
            return Err(invalid(
                given,
                "isn't a plain path to a file under .mdkg/ (no `.`, `..` or empty segment)",
            ));
        }
        let path = Path::new(given);
        if std::fs::symlink_metadata(graph.join(path)).is_ok_and(|m| m.is_dir()) {
            return Err(invalid(given, "names a folder").with_hint("Name its files."));
        }
        if ignore_case {
            match other_case(graph, &segments) {
                Ok(None) => {}
                Ok(Some(on_disk)) => {
                    return Err(invalid(
                        given,
                        &format!("is spelled {on_disk} on this case-insensitive disk"),
                    )
                    .with_hint("Name the path as it's spelled on disk."));
                }
                Err(why) => {
                    return Err(invalid(
                        given,
                        &format!(
                            "can't be checked against the disk's spelling on this \
                             case-insensitive disk: {why}"
                        ),
                    )
                    .with_hint("Make each folder on the path listable, then commit again."));
                }
            }
        }
        named.push(path.to_path_buf());
    }
    Ok(named)
}

/// Whether the graph checkout sets `core.ignorecase` (git sets it at init
/// on a case-insensitive disk), read in-process from the repository's
/// config and the checkout's own `config.worktree`: set in either counts,
/// and so does unreadable, since the check it gates only refuses more.
fn ignores_case(graph: &Path) -> bool {
    let Ok(checkout) = mdkg_git::checked_worktree(graph) else {
        return true;
    };
    let set = |value: io::Result<Option<String>>| match value {
        Ok(Some(v)) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "true" | "yes" | "on" | "1" | ""
        ),
        Ok(None) => false,
        Err(_) => true,
    };
    set(mdkg_git::own_config_value(
        &checkout.common,
        "core.ignorecase",
    )) || set(mdkg_git::worktree_config_value(
        &checkout.git_dir,
        "core.ignorecase",
    ))
}

/// On a case-insensitive disk, the spelling on disk of the first segment
/// of `segments` (a path under `graph`) that the disk holds only in another
/// case, up to it; `None` when each existing segment is listed exactly as
/// given, or the path goes on where nothing is (or under a file). git folds
/// such a name onto the existing entry; a commit that took it as given
/// would add a second, differently-cased path for one file.
/// A folder on the path that can't be listed (one
/// with execute but no read permission still opens a known name) is an
/// error, never a pass: its spelling can't be verified.
fn other_case(graph: &Path, segments: &[&str]) -> Result<Option<String>, String> {
    let mut dir = graph.to_path_buf();
    let mut spelled = Vec::new();
    for segment in segments {
        let unlisted = |e: io::Error| format!("{}: {e}", dir.display());
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotADirectory => return Ok(None),
            Err(e) => return Err(unlisted(e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(unlisted)?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        if names.iter().any(|n| n == segment) {
            spelled.push((*segment).to_owned());
            dir.push(segment);
            continue;
        }
        let folded = segment.to_lowercase();
        let Some(variant) = names.into_iter().find(|n| n.to_lowercase() == folded) else {
            return Ok(None);
        };
        spelled.push(variant);
        return Ok(Some(spelled.join("/")));
    }
    Ok(None)
}

/// The `graph.checkout_sync` operation: keeps main and the graph
/// checkout's branch on one line of history, under the graph writer's
/// lock ([`worktree::sync_checkout`]). Main is the branch the
/// repository's own config names (`mdkg.mainRef`, else `main`), never one
/// the environment redirects. A divergence where a file changed on both
/// sides is refused (`graph.checkout_diverged`), naming both heads, and
/// nothing changes. With `only_mdkg`, a move of main by any file outside
/// `.mdkg/` is refused too (`graph.checkout_outside_mdkg`).
pub(crate) fn checkout_sync(call: &Call, req: &CheckoutSyncRequest) -> Report<CheckoutSyncData> {
    crate::op::done(sync_in(call.top(), req.only_mdkg).map(|d| (d, Vec::new())))
}

fn sync_in(top: &Path, only_mdkg: bool) -> Result<CheckoutSyncData, GraphError> {
    let graph = graph_checkout(top)?;
    let main_ref = format!("refs/heads/{}", mdkg_git::configured_main_ref(&graph));
    let synced =
        worktree::sync_checkout(&graph, &main_ref, only_mdkg).map_err(|e| e.into_graph_error())?;
    let (outcome, main_before, main, graph_before, graph_now, merge) = match synced {
        CheckoutSync::InStep { head } => (
            "in_step",
            head.clone(),
            head.clone(),
            head.clone(),
            head,
            None,
        ),
        CheckoutSync::GraphForwarded { from, to } => {
            ("graph_forwarded", to.clone(), to.clone(), from, to, None)
        }
        CheckoutSync::MainForwarded { from, to } => {
            ("main_forwarded", from, to.clone(), to.clone(), to, None)
        }
        CheckoutSync::Merged { main, graph, merge } => (
            "merged",
            main,
            merge.clone(),
            graph,
            merge.clone(),
            Some(merge),
        ),
    };
    Ok(CheckoutSyncData {
        checkout: graph.display().to_string(),
        outcome: outcome.into(),
        main_ref,
        main_before,
        main,
        graph_before,
        graph: graph_now,
        merge,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_cleaned_as_git_cleans_one() {
        assert_eq!(cleaned("one").unwrap(), "one\n");
        assert_eq!(
            cleaned("\n\nsubject  \n\n\n\nbody \n\n").unwrap(),
            "subject\n\nbody\n"
        );
        assert!(cleaned(" \n\n").is_err());
    }

    #[test]
    fn only_plain_files_under_mdkg_are_named() {
        let dir = std::env::temp_dir().join(format!("mdkg-graph-write-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
        let ok = named_paths(&dir, &[".mdkg/work/a.md".into()]).unwrap();
        assert_eq!(ok, vec![PathBuf::from(".mdkg/work/a.md")]);
        for bad in [
            "src/a.rs",
            "/abs/.mdkg/a.md",
            ".mdkg",
            ".mdkg/../src/a.rs",
            ".mdkg/./a.md",
            ".mdkg//a.md",
            "./.mdkg/a.md",
            ".mdkg/work",
            ".mdkg/work/",
        ] {
            let e = named_paths(&dir, &[bad.into()]).expect_err(bad);
            assert_eq!(e.diagnostic.code, Code::GraphWriteInvalid, "{bad}");
        }
        assert!(named_paths(&dir, &[]).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// The scoped commit's path checks reach the graph commit too: with
    /// core.ignoreCase on, a non-ASCII file under `.mdkg/` refuses, nothing
    /// committed.
    #[test]
    fn a_graph_commit_refuses_a_non_ascii_name_with_ignore_case_on() {
        let dir = std::env::temp_dir().join(format!("mdkg-graph-nonascii-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
        crate::test_git::init(&dir, "mdkg-graph");
        git(&dir, &["config", "core.ignoreCase", "true"]);
        std::fs::write(dir.join(".mdkg/work/a.md"), "a\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "start"]);
        let name = PathBuf::from(".mdkg/work/\u{e9}.md");
        std::fs::write(dir.join(&name), "e\n").unwrap();
        let ident = mdkg_git::plumbing::Ident {
            name: "T".into(),
            email: "t@example.invalid".into(),
            offset_minutes: 0,
            reflog_seconds: None,
        };
        let tip = || mdkg_git::commit::expected_head(&dir).unwrap().commit;
        let before = tip();
        let made = commit_named(
            &dir,
            std::slice::from_ref(&name),
            "m\n",
            &ident,
            &mut |_| Ok(()),
        );
        let why = match made {
            Err(Stopped::Refused(e)) => e
                .get_ref()
                .and_then(|e| e.downcast_ref::<mdkg_git::commit::Refusal>())
                .cloned(),
            other => panic!("not refused: {other:?}"),
        };
        assert_eq!(
            why,
            Some(mdkg_git::commit::Refusal::NonAscii { path: name })
        );
        assert_eq!(tip(), before);
        std::fs::remove_dir_all(&dir).ok();
    }
}
