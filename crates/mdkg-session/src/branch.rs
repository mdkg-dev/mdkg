//! The branches a worker may work on: the protected list (R33) and the
//! checks a worker's branch passes before its worktree is made on it
//! (ASCII, unprotected, refs stored as files, held by no other worktree).
//! The turn's own check of a checked-out branch is the launcher's.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{CODE_BRANCH, RunError};
use crate::launcher_git::{git_in, list_worktrees};

/// The refs a protected list names beside `main`, `master` and the
/// configured ones, each from its config value, never the environment
/// (R33).
#[derive(Debug, Clone, Copy, Default)]
pub struct ProtectedRefs<'a> {
    /// `mdkg.mainRef`: a short name, a branch, or a remote-tracking ref.
    pub main_ref: Option<&'a str>,
    /// The graph ref (`mdkg.graph.ref`'s full name).
    pub graph_ref: Option<&'a str>,
    /// The graph's ref on its remote (`graph.remoteRef`).
    pub remote_ref: Option<&'a str>,
}

/// A ref as a protected list names it. A branch (`refs/heads/x`) is `x`.
/// A remote-tracking ref (`refs/remotes/<remote>/x`) is `x`, and since a
/// remote's name may hold a `/`, each shorter tail too. A short name is
/// itself and, when it holds a `/` (`origin/trunk`, which `mainRef` may
/// mean as a remote-tracking ref), each tail after one, so `trunk` is
/// protected whichever the name resolves to. Any other full ref is
/// whole.
fn protected_names(name: &str) -> Vec<&str> {
    fn tails(s: &str) -> Vec<&str> {
        s.match_indices('/')
            .map(|(i, _)| &s[i + 1..])
            .filter(|t| !t.is_empty())
            .collect()
    }
    let name = name.trim();
    if let Some(short) = name.strip_prefix("refs/heads/") {
        vec![short]
    } else if let Some(rest) = name.strip_prefix("refs/remotes/") {
        tails(rest)
    } else if name.starts_with("refs/") {
        vec![name]
    } else {
        std::iter::once(name).chain(tails(name)).collect()
    }
}

/// The protected list (R33): `main`, `master`, `mainRef`'s short name
/// (for a local or remote-tracking ref), the graph ref's branch and
/// `graph.remoteRef`'s, then the named branches, without repeats.
pub fn protected_refs(refs: &ProtectedRefs<'_>, names: &[String]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    let configured = [refs.main_ref, refs.graph_ref, refs.remote_ref];
    let given = ["main", "master"]
        .into_iter()
        .chain(configured.into_iter().flatten().flat_map(protected_names))
        .chain(names.iter().map(String::as_str));
    for n in given {
        if !n.is_empty() && !all.iter().any(|a| a == n) {
            all.push(n.to_string());
        }
    }
    all
}

/// [`protected_refs`] with only the main branch configured.
pub fn protected(main_ref: &str, names: &[String]) -> Vec<String> {
    protected_refs(
        &ProtectedRefs {
            main_ref: Some(main_ref),
            ..ProtectedRefs::default()
        },
        names,
    )
}

/// What a worker's branch is checked against: the only branch the launcher
/// commits to is the agent's own.
#[derive(Debug, Clone)]
pub struct BranchRule {
    /// The repository's git common dir.
    pub common: PathBuf,
    /// The agent's name.
    pub agent: String,
    /// The agent's own branch ([`crate::orchestration::Names::branch_for`]).
    pub own: String,
    /// The names every agent's own branch is made from: a side branch
    /// another defined agent's own branch claims isn't this agent's.
    pub names: crate::orchestration::Names,
    pub protect: Vec<String>,
    /// The worktree the turn runs in, where the graph-ref settings are
    /// read; `None` for a worktree not made yet (the repository's first).
    pub top: Option<PathBuf>,
}

/// A value from the repository's own config file only, never a worktree's
/// `config.worktree`, which an agent could write.
fn common_config(common: &Path, key: &str) -> Option<String> {
    let file = common.join("config");
    let file = file.to_str()?;
    let out = git_in(common, &["config", "--file", file, "--get", key]).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A ref-name file in a git folder (`HEAD`, `BISECT_START`…): none when
/// it's missing; anything else that isn't a small plain file fails closed,
/// so a held branch is never missed.
fn ref_file(path: &Path, cap: u64) -> Result<Option<String>, RunError> {
    let unreadable = || {
        RunError::failure(
            CODE_BRANCH,
            format!("{} can't be read as a ref name", path.display()),
        )
    };
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable()),
        Ok(m) if !m.is_file() || m.len() > cap => return Err(unreadable()),
        Ok(_) => {}
    }
    fs::read_to_string(path).map(Some).map_err(|_| unreadable())
}

/// The refs a worktree's git folder holds, as git's own guard counts them
/// (and as mdkg-coord-sqlite's `held_refs` does): HEAD's branch, one being
/// bisected, one being rebased, and those a `rebase --update-refs` will
/// move.
pub fn held_refs(admin: &Path) -> Result<Vec<String>, RunError> {
    let mut held = Vec::new();
    if let Some(head) = ref_file(&admin.join("HEAD"), 4096)?
        && let Some(r) = head.trim_end().strip_prefix("ref: ")
    {
        held.push(r.to_string());
    }
    if let Some(name) = ref_file(&admin.join("BISECT_START"), 4096)? {
        let name = name.trim();
        if !name.is_empty() {
            held.push(if name.starts_with("refs/") {
                name.to_string()
            } else {
                format!("refs/heads/{name}")
            });
        }
    }
    for state in ["rebase-merge", "rebase-apply"] {
        if let Some(name) = ref_file(&admin.join(state).join("head-name"), 4096)? {
            held.push(name.trim().to_string());
        }
    }
    if let Some(list) = ref_file(&admin.join("rebase-merge").join("update-refs"), 1 << 20)? {
        held.extend(list.lines().step_by(3).map(|r| r.trim().to_string()));
    }
    Ok(held)
}

/// Whether the repository's disk folds letter case: a disk can whatever the
/// config says.
pub fn folds_case(rule: &BranchRule) -> bool {
    common_config(&rule.common, "core.ignorecase").is_some_and(|v| v == "true")
        || cfg!(any(target_vendor = "apple", target_os = "windows"))
}

/// Two ref names, compared as the disk would.
pub fn same_name(folds: bool, a: &str, b: &str) -> bool {
    if folds {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Every worktree's git folder: each linked one's, and the main checkout's
/// unless the repository is bare.
pub fn worktree_admins(rule: &BranchRule) -> Vec<PathBuf> {
    let mut admins: Vec<PathBuf> = fs::read_dir(rule.common.join("worktrees"))
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default();
    if common_config(&rule.common, "core.bare").is_none_or(|v| v != "true") {
        admins.push(rule.common.clone());
    }
    admins
}

/// The protected branches (R33), as the push hook finds them: `main`,
/// `master`, and the short names of `mdkg.mainRef`, the graph ref and
/// `graph.remoteRef`, each from the repository's own config (never the
/// turn's options or `$MDKG_MAIN_REF`, which an agent's shell sets), with
/// the agent's `protect` list. Graph-ref settings that can't be read refuse
/// the turn rather than guess.
fn protected_branches(rule: &BranchRule) -> Result<Vec<String>, RunError> {
    // Read in a worktree: git refuses the graph-ref lookup in the common
    // dir itself.
    let trusted = std::env::var_os(mdkg_git::TRUSTED_WORKTREE_ENV)
        .map(PathBuf::from)
        .filter(|t| t.is_absolute() && t.is_dir());
    let top = match (&rule.top, trusted) {
        (Some(top), _) if top.is_dir() => top.clone(),
        // A planned worktree isn't made yet: the launcher's pinned one,
        // where alone it can resolve, else the repository's first.
        (_, Some(trusted)) => trusted,
        _ => list_worktrees(&rule.common)?
            .tops()
            .into_iter()
            // A bare repository's "main" is the common dir itself.
            .find(|t| t.is_dir() && fs::canonicalize(t).ok() != fs::canonicalize(&rule.common).ok())
            .ok_or_else(|| {
                RunError::usage(
                    CODE_BRANCH,
                    "can't tell the protected branches: the repository has no worktree",
                )
            })?,
    };
    match mdkg_graph::graphref::resolve(&top) {
        Ok(Some(graph)) => Ok(protected_refs(
            &ProtectedRefs {
                main_ref: graph.main_ref.as_deref(),
                graph_ref: Some(&graph.name),
                remote_ref: graph.remote.as_ref().map(|r| r.remote_ref.as_str()),
            },
            &rule.protect,
        )),
        // Checkout mode: `mdkg.mainRef` as the common config file holds it.
        Ok(None) => {
            let main = common_config(&rule.common, "mdkg.mainRef");
            Ok(protected_refs(
                &ProtectedRefs {
                    main_ref: main.as_deref(),
                    ..ProtectedRefs::default()
                },
                &rule.protect,
            ))
        }
        Err(e) => Err(RunError::usage(
            CODE_BRANCH,
            format!(
                "can't tell the protected branches: {}",
                crate::digest::clean(&e.to_string())
            ),
        )
        .with_hint("check mdkg.graph.ref and mdkg.mainRef in the repository's git config")),
    }
}

/// Refuses a protected branch, compared as the disk would.
pub fn refuse_protected(rule: &BranchRule, branch: &str, full: &str) -> Result<(), RunError> {
    let folds = folds_case(rule);
    let same = |a: &str, b: &str| same_name(folds, a, b);
    if protected_branches(rule)?
        .iter()
        .any(|p| same(p, branch) || same(p, full))
    {
        return Err(RunError::usage(
            CODE_BRANCH,
            format!("a worker never works on the protected branch {branch}"),
        )
        .with_hint("give the worker a feature branch in its own worktree"));
    }
    Ok(())
}

/// [`check_branch`] for a planned worktree, which has no checkout yet: the
/// branch it will be made on (the pattern's) must be ASCII, unprotected,
/// in a repository that stores refs as files, and checked out in no other
/// worktree, where `git worktree add` would refuse it (review of b9bc3d0).
pub fn check_planned_branch(rule: &BranchRule) -> Result<String, RunError> {
    let refuse = |why: String| RunError::usage(CODE_BRANCH, why);
    let branch = rule.own.clone();
    let full = format!("refs/heads/{branch}");
    if !full.is_ascii() {
        return Err(refuse(format!(
            "branch names must be ASCII; {} isn't",
            crate::digest::clean(&branch)
        )));
    }
    mdkg_git::require_files_ref_storage(&rule.common).map_err(|error| {
        refuse(format!(
            "ref storage couldn't be verified as files: {error}"
        ))
        .with_hint(
            "workers need refs stored as files (not reftable); check that Git runs and the \
             repository has a readable, valid common Git config",
        )
    })?;
    refuse_protected(rule, &branch, &full)?;
    let folds = folds_case(rule);
    for admin in worktree_admins(rule) {
        if held_refs(&admin)?
            .iter()
            .any(|r| same_name(folds, r, &full))
        {
            return Err(refuse(format!(
                "{branch} is checked out, bisected or rebased in another worktree, so the \
                 agent's worktree can't be made on it"
            ))
            .with_hint("run the agent in that worktree with --cwd, or free the branch there"));
        }
    }
    Ok(branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_main_branch_is_always_protected() {
        assert_eq!(
            protected("refs/heads/trunk", &[]),
            ["main", "master", "trunk"]
        );
        assert_eq!(
            protected("main", &["release".into()]),
            ["main", "master", "release"]
        );
        // A remote-tracking main ref is its branch's short name (R33).
        assert_eq!(
            protected("refs/remotes/origin/trunk", &[]),
            ["main", "master", "trunk"]
        );
        assert_eq!(protected("refs/remotes/origin", &[]), ["main", "master"]);
        // The short form mainRef may mean as a remote-tracking ref
        // protects its branch too (review of 68846039), and a remote whose
        // name holds a `/` protects every tail.
        assert_eq!(
            protected("origin/trunk", &[]),
            ["main", "master", "origin/trunk", "trunk"]
        );
        assert_eq!(
            protected("refs/remotes/team/up/trunk", &[]),
            ["main", "master", "up/trunk", "trunk"]
        );
        assert_eq!(
            protected("release/1.0", &[]),
            ["main", "master", "release/1.0", "1.0"]
        );
    }

    #[test]
    fn the_graph_ref_and_its_remote_ref_are_protected() {
        for branch in ["mdkg-sync", "mdkg-graph"] {
            let graph_ref = format!("refs/heads/{branch}");
            let refs = ProtectedRefs {
                main_ref: Some("refs/remotes/upstream/trunk"),
                graph_ref: Some(&graph_ref),
                remote_ref: Some("refs/heads/team-graph"),
            };
            assert_eq!(
                protected_refs(&refs, &["release".into(), "trunk".into()]),
                ["main", "master", "trunk", branch, "team-graph", "release"]
            );
        }
        // A graph ref outside `refs/heads/` is kept whole.
        let refs = ProtectedRefs {
            graph_ref: Some("refs/graphs/mdkg"),
            ..ProtectedRefs::default()
        };
        assert_eq!(
            protected_refs(&refs, &[]),
            ["main", "master", "refs/graphs/mdkg"]
        );
    }
}
