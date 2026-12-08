//! Committed migration detection, shared by doctor and migrate.

use crate::leases::repo::Repo;
use crate::store::git_error;
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;
use serde_json::Value;
use std::path::Path;

/// Runs the hardened Git command and returns its stdout on success.
/// `git diff --no-index` reports differences with exit code 1, which is
/// accepted only when stdout holds diff output and stderr is empty (so
/// missing/unreadable input errors that also exit 1 still fail).
pub fn run(top: &Path, args: &[&str], input: Option<&[u8]>) -> std::io::Result<Vec<u8>> {
    let out = mdkg_git::command(top).args(args).run(input)?;
    let mut rest = args;
    while rest.len() >= 2 && matches!(rest[0], "-c" | "-C") {
        rest = &rest[2..];
    }
    let diff_no_index = rest.starts_with(&["diff", "--no-index"]);
    let diff_ok = diff_no_index
        && out.status.code() == Some(1)
        && !out.stdout.is_empty()
        && out.stderr.is_empty();
    if !(out.status.success() || diff_ok) {
        return Err(std::io::Error::other(format!(
            "git {} failed: {}",
            rest.first().copied().unwrap_or("git"),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

fn rev(top: &Path, name: &str) -> Option<String> {
    run(
        top,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ],
        None,
    )
    .ok()
    .and_then(|b| String::from_utf8(b).ok())
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// The migrated main for the graph whose config is at `config_rel`
/// in `top`, without gathering the graph.
pub fn migrated_main_at(top: &Path, config_rel: &str) -> Result<Option<String>, GraphError> {
    Ok(migrated_copies(top, config_rel, None)?
        .into_iter()
        .next()
        .map(|(name, _)| name))
}

/// The migrated copies of main, by name and commit: `explicit`, or the
/// main branch and its remote-tracking copies, whichever are migrated.
pub fn migrated_copies(
    top: &Path,
    config_rel: &str,
    explicit: Option<&str>,
) -> Result<Vec<(String, String)>, GraphError> {
    let mut names = Vec::new();
    match explicit {
        Some(r) => names.push(r.to_string()),
        None => {
            let main = mdkg_git::main_ref(top);
            names.push(format!("refs/heads/{main}"));
            let out = run(
                top,
                &["for-each-ref", "--format=%(refname)", "refs/remotes"],
                None,
            )
            .map_err(git_error)?;
            for r in String::from_utf8_lossy(&out).lines() {
                // `refs/remotes/<remote>/<main>`, where main may have
                // slashes of its own (`release/0.7`).
                if r.strip_prefix("refs/remotes/")
                    .and_then(|rest| rest.split_once('/'))
                    .is_some_and(|(_, branch)| branch == main)
                {
                    names.push(r.to_string());
                }
            }
        }
    }
    let head = rev(top, "HEAD").unwrap_or_default();
    let mut migrated: Vec<(String, String)> = Vec::new();
    for name in names {
        let Some(tip) = rev(top, &name) else {
            if explicit.is_some() {
                return Err(GraphError::not_found(
                    Code::MigrateUnsupported,
                    format!("--against {name} names no commit"),
                ));
            }
            continue;
        };
        if tip == head || !has_graph_id(show(top, &tip, config_rel)) {
            if explicit.is_some() {
                return Err(GraphError::failure(
                    Code::MigrateUnsupported,
                    format!("--against {name} isn't migrated"),
                )
                .with_hint("leave --against out to migrate the branch on its own"));
            }
            continue;
        }
        if !migrated.iter().any(|(_, t)| *t == tip) {
            migrated.push((name, tip));
        }
    }
    Ok(migrated)
}

pub fn show(top: &Path, commit: &str, path: &str) -> Option<Vec<u8>> {
    run(top, &["show", &format!("{commit}:{path}")], None).ok()
}

fn has_graph_id(bytes: Option<Vec<u8>>) -> bool {
    bytes
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v.get("graph_id").is_some())
}

/// How to go on with a branch cut before main's migration.
pub fn branch_cut_hint() -> String {
    format!(
        "merge main into this branch first, taking main's file for each node that conflicts \
         and redoing this branch's change in it; a node only this branch has must be made \
         again on 0.7 (`{} new`)",
        BIN
    )
}

/// What `migrate` would say about this checkout's graph with no
/// `graph_id`, for `doctor` (e2e 0.7.1 B14): a branch cut before main's
/// migration is refused, so it gets that guidance, not `migrate`.
pub(super) fn unmigrated_hint(repo: &Repo) -> String {
    let config_rel = format!("{}{}", repo.prefix, mdkg_graph::config::CONFIG_PATH);
    match migrated_main_at(&repo.top, &config_rel) {
        Ok(Some(main)) => format!(
            "{main} is already migrated, so `{BIN} migrate` refuses this branch: {}",
            branch_cut_hint()
        ),
        _ => format!("`{BIN} migrate` moves a 0.6.0 graph to 0.7 (dry run first)"),
    }
}
