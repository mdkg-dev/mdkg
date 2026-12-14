use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mdkg_git as git;
use mdkg_git::history::{ancestor_args, ancestor_status};

use super::{
    BRANCH, advance_checkout, changed_paths, checkout_of, common_read, forward_branch, graph_head,
    lock_graph_writer, names_from, output, paths_clear, refused, tracked_in_process,
};
use crate::RunError;

/// What [`sync_checkout`] did. Commits are full ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutSync {
    /// Main and the graph branch were at one commit already.
    InStep { head: String },
    /// The graph checkout fast-forwarded to main.
    GraphForwarded { from: String, to: String },
    /// Main fast-forwarded to the graph branch.
    MainForwarded { from: String, to: String },
    /// The two had diverged with no file changed on both sides: main was
    /// merged into the graph branch (`merge`), then main fast-forwarded to it.
    Merged {
        main: String,
        graph: String,
        merge: String,
    },
}

/// The subject of a new graph branch's [`sync_checkout`] merge.
pub const SYNC_MERGE_SUBJECT: &str =
    "graph: merge main into mdkg-sync (no file changed on both sides)";

/// Keeps main (`main_ref`) and the graph checkout's branch on one line of
/// history, under the graph-worktree lock: fast-forwards whichever is
/// behind; when they've diverged and no file changed on both sides since
/// their merge base, merges main into the graph branch and fast-forwards
/// main to the merge. Never forces. Any file changed on both sides refuses
/// (`graph.checkout_diverged`), naming both heads and the files, and
/// changes nothing.
///
/// A branch a worktree has checked out moves by `git merge --ff-only` in
/// that worktree (git updates its files); a branch no worktree has checked
/// out moves by compare-and-swap of its ref. The merge's tree is computed
/// first as objects only (`git merge-tree --write-tree`), checked, then
/// committed (`git commit-tree`, the graph branch first) and both branches
/// fast-forwarded to it. Ancestry and changed files are read in-process.
///
/// With `only_mdkg`, main moves only when every file it would gain is
/// under `.mdkg/`: the files that differ between main and the commit or
/// merge tree it would move to are read under the same lock, before
/// anything is written, and
/// any other path refuses (`graph.checkout_outside_mdkg`, naming them) and
/// changes nothing. The graph branch taking main's files is never refused.
pub fn sync_checkout(
    root: &Path,
    main_ref: &str,
    only_mdkg: bool,
) -> Result<CheckoutSync, RunError> {
    let Some(_guard) = lock_graph_writer(root)? else {
        return Err(refused("a checkout sync runs in the graph checkout"));
    };
    let root = git::toplevel(root).map_err(|e| RunError::io("can't find graph checkout", e))?;
    let common = git::common_dir(&root).map_err(|e| RunError::io("can't find git folder", e))?;
    let main = format!(
        "refs/heads/{}",
        main_ref.strip_prefix("refs/heads/").unwrap_or(main_ref)
    );
    let graph_ref = graph_head(&root).ok_or_else(|| refused("HEAD left the graph branch"))?;
    let branch = graph_ref.strip_prefix("refs/heads/").unwrap_or(&graph_ref);
    let m = git::commit_of(&root, &main).map_err(|e| RunError::io("can't read main", e))?;
    let g = git::commit_of(&root, "HEAD").map_err(|e| RunError::io("can't read graph HEAD", e))?;
    if m == g {
        return Ok(CheckoutSync::InStep { head: g });
    }
    if is_ancestor(&common, &g, &m)? {
        let synced = advance_checkout(&root, main_ref, false, true)?;
        if let Some(reason) = synced.reason {
            return Err(RunError::failure("io.write_failed", reason));
        }
        return Ok(CheckoutSync::GraphForwarded { from: g, to: m });
    }
    if is_ancestor(&common, &m, &g)? {
        if only_mdkg {
            only_under_mdkg(
                &main,
                &m,
                &g,
                &changed_names(&common, &Some(m.clone()), &g)?,
            )?;
        }
        forward_branch(&common, &main, &m, &g)?;
        return Ok(CheckoutSync::MainForwarded { from: m, to: g });
    }
    let base = merge_base(&common, &m, &g)?;
    let on_main = changed_names(&common, &base, &m)?;
    let on_graph = changed_names(&common, &base, &g)?;
    let both: Vec<&String> = on_main.intersection(&on_graph).collect();
    if base.is_none() || !both.is_empty() {
        let files = both
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(RunError::new(
            crate::error::ErrorKind::Conflict,
            "graph.checkout_diverged",
            format!(
                "main {m} and {branch} {g} have diverged{}; changing nothing",
                if base.is_none() {
                    ", with no common history".to_owned()
                } else {
                    format!(" and both changed: {files}")
                }
            ),
        )
        .with_hint("Merge the two by hand, resolving the files both changed, then sync again."));
    }
    // The merge is computed first, as objects only (`merge-tree`), so
    // every check judges the tree main would take, and a refusal leaves
    // both branches, the graph checkout and its ORIG_HEAD as they were.
    let tree = merged_tree(&root, &main, &m, branch, &g)?;
    if only_mdkg {
        only_under_mdkg(
            &main,
            &m,
            &format!("its merge with {branch} {g} (tree {tree})"),
            &changed_names(&common, &Some(m.clone()), &tree)?,
        )?;
    }
    // Main must be able to take the merge before the merge is made: its
    // checkout's files where the merge writes are checked first, so a
    // failed sync changes nothing.
    main_can_forward(&common, &main, &m, &m, &tree)?;
    let legacy_subject;
    let subject = if branch == BRANCH {
        SYNC_MERGE_SUBJECT
    } else {
        legacy_subject = format!("graph: merge main into {branch} (no file changed on both sides)");
        &legacy_subject
    };
    let made = output(
        &root,
        &["commit-tree", &tree, "-p", &g, "-p", &m, "-m", subject],
    )?;
    let merge = String::from_utf8_lossy(&made.stdout).trim().to_owned();
    if !made.status.success() || merge.is_empty() {
        return Err(RunError::failure(
            "io.write_failed",
            format!(
                "git can't write the merge of main {m} into {branch} {g}: {}; changing nothing",
                String::from_utf8_lossy(&made.stderr).trim()
            ),
        ));
    }
    // The graph branch takes only the checked merge, by fast-forward in its
    // checkout (git updates its files; a refusal writes nothing).
    if graph_head(&root).as_deref() != Some(&graph_ref) {
        return Err(refused("HEAD left the graph branch while syncing"));
    }
    forward_branch(&common, &graph_ref, &g, &merge)?;
    if let Err(failed) = forward_branch(&common, &main, &m, &merge) {
        // Put the graph branch back, so the sync changes nothing.
        let restored = graph_head(&root).as_deref() == Some(&graph_ref)
            && output(&root, &["reset", "--keep", "-q", &g]).is_ok_and(|o| o.status.success())
            && git::commit_of(&root, "HEAD").is_ok_and(|head| head == g);
        let mut failed = failed;
        failed.message = if restored {
            format!(
                "{}; {branch} was put back to {g}, and nothing changed",
                failed.message
            )
        } else {
            format!(
                "{}; {branch} holds the merge {merge} and couldn't be put back to {g}",
                failed.message
            )
        };
        return Err(failed);
    }
    Ok(CheckoutSync::Merged {
        main: m,
        graph: g,
        merge,
    })
}

/// The tree of main (`main`, at `m`) merged into the graph branch at `g`,
/// as `git merge` would make it, written as objects only by `git
/// merge-tree --write-tree` (no ref, index or file changes). A merge
/// that doesn't come out clean (a rename on one side and a change on the
/// other) refuses (`graph.checkout_diverged`), naming its files.
fn merged_tree(
    root: &Path,
    main: &str,
    m: &str,
    branch: &str,
    g: &str,
) -> Result<String, RunError> {
    let out = output(
        root,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            g,
            m,
        ],
    )?;
    let mut fields = out.stdout.split(|b| *b == 0);
    let tree = fields
        .next()
        .map(|t| String::from_utf8_lossy(t).trim().to_owned())
        .unwrap_or_default();
    match out.status.code() {
        Some(0) if !tree.is_empty() => Ok(tree),
        Some(1) => {
            let mut files: Vec<String> = fields
                .take_while(|f| !f.is_empty())
                .map(|f| String::from_utf8_lossy(f).into_owned())
                .collect();
            files.dedup();
            Err(RunError::new(
                crate::error::ErrorKind::Conflict,
                "graph.checkout_diverged",
                format!(
                    "{main} {m} and {branch} {g} have diverged and don't merge cleanly: {}; changing nothing",
                    files.join(", ")
                ),
            )
            .with_hint("Merge the two by hand, resolving those files, then sync again."))
        }
        code => Err(RunError::failure(
            "io.git_failed",
            format!(
                "git can't merge {main} {m} into {branch} {g} (exit {}): {}",
                code.unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        )),
    }
}

/// How many of the paths outside `.mdkg/` a refusal names; it counts the
/// rest.
const OUTSIDE_NAMED: usize = 50;

/// [`sync_checkout`]'s guard: refuses (`graph.checkout_outside_mdkg`) when
/// any of `gains`, the files main (`main`, at `m`) would gain by moving to
/// `to`, isn't under `.mdkg/`, naming them.
fn only_under_mdkg(
    main: &str,
    m: &str,
    to: &str,
    gains: &BTreeSet<String>,
) -> Result<(), RunError> {
    let outside: Vec<&str> = gains
        .iter()
        .map(String::as_str)
        .filter(|p| !p.starts_with(".mdkg/"))
        .collect();
    if outside.is_empty() {
        return Ok(());
    }
    let mut named = outside
        .iter()
        .take(OUTSIDE_NAMED)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if outside.len() > OUTSIDE_NAMED {
        named.push_str(&format!(", and {} more", outside.len() - OUTSIDE_NAMED));
    }
    Err(RunError::new(
        crate::error::ErrorKind::Conflict,
        "graph.checkout_outside_mdkg",
        format!(
            "{main} {m} would gain files outside .mdkg/ by moving to {to}: {named}; changing nothing"
        ),
    )
    .with_hint("Land those files on main through their own reviewed path, then sync again."))
}

/// Whether main's checkout, if a worktree has main checked out, can take
/// the changes from `base` to `graph` (a commit or a tree) by
/// fast-forward: none of
/// those paths holds a tracked change there, or untracked or ignored
/// content where an incoming file goes (`graph.checkout_blocked`).
fn main_can_forward(
    common: &Path,
    main: &str,
    m: &str,
    base: &str,
    graph: &str,
) -> Result<(), RunError> {
    let Some(top) = checkout_of(common, main)? else {
        return Ok(());
    };
    let blocked = |why: String| {
        RunError::new(
            crate::error::ErrorKind::Conflict,
            "graph.checkout_blocked",
            format!(
                "{main} in {} can't take the graph branch's changes: {why}; changing nothing",
                top.display()
            ),
        )
        .with_hint(format!(
            "Commit, move or remove what's in the way (git -C {} status), then sync again.",
            top.display()
        ))
    };
    let head = git::commit_of(&top, "HEAD").map_err(|e| RunError::io("can't read HEAD", e))?;
    if head != m {
        return Err(blocked(format!("its HEAD is {head}, not {m}")));
    }
    let changes = changed_paths(&top, base, graph)?;
    let read = git::checked_worktree(&top).map_or(Ok(None), |c| tracked_in_process(&c));
    let changed: Vec<PathBuf> = match read.map_err(|why| blocked(why.to_string()))? {
        Some(t) => t.staged.into_iter().chain(t.unstaged).collect(),
        None => names_from(output(
            &top,
            &["diff-index", "--name-only", "-z", "HEAD", "--"],
        )?)?,
    };
    let touched: Vec<String> = changes
        .iter()
        .filter(|c| changed.contains(&c.path))
        .map(|c| c.path.display().to_string())
        .collect();
    if !touched.is_empty() {
        return Err(blocked(format!(
            "tracked changes to {}",
            touched.join(", ")
        )));
    }
    paths_clear(&top, &changes).map_err(blocked)
}

/// Whether the commit `a` is in the history of `b`.
pub(super) fn is_ancestor(common: &Path, a: &str, b: &str) -> Result<bool, RunError> {
    let (answer, code) = ancestry(common, a, b)?;
    answer.ok_or_else(|| {
        RunError::failure(
            "io.git_failed",
            format!("git can't tell whether {a} is in {b}'s history (exit {code})"),
        )
    })
}

fn ancestry(common: &Path, a: &str, b: &str) -> Result<(Option<bool>, i32), RunError> {
    let code = common_read(common, &ancestor_args(a, b))?.0;
    Ok((ancestor_status(Some(code)), code))
}

/// Why `old` cannot fast-forward to `target`, when history blocks it.
pub(super) fn fast_forward_ancestry_blocker(
    common: &Path,
    old: &str,
    target: &str,
) -> Result<Option<&'static str>, RunError> {
    Ok(match ancestry(common, old, target)?.0 {
        Some(true) => None,
        Some(false) => Some(match ancestry(common, target, old)?.0 {
            Some(true) => "ahead",
            Some(false) => "diverged",
            None => "ancestry unavailable",
        }),
        None => Some("ancestry unavailable"),
    })
}

/// The merge base of `a` and `b`, or `None` when they share no history.
fn merge_base(common: &Path, a: &str, b: &str) -> Result<Option<String>, RunError> {
    let (code, out) = common_read(common, &["merge-base", "--end-of-options", a, b])?;
    match code {
        0 => Ok(Some(String::from_utf8_lossy(&out).trim().to_owned())),
        1 => Ok(None),
        code => Err(RunError::failure(
            "io.git_failed",
            format!("git can't find the merge base of {a} and {b} (exit {code})"),
        )),
    }
}

/// The files that differ between the commits `base` (none: nothing to
/// compare) and `tip`.
fn changed_names(
    common: &Path,
    base: &Option<String>,
    tip: &str,
) -> Result<BTreeSet<String>, RunError> {
    let Some(base) = base else {
        return Ok(BTreeSet::new());
    };
    let (code, out) = common_read(
        common,
        &[
            "diff-tree",
            "--ignore-submodules=none",
            "-r",
            "--no-commit-id",
            "--no-renames",
            "--name-only",
            "-z",
            base,
            tip,
        ],
    )?;
    if code != 0 {
        return Err(RunError::failure(
            "io.git_failed",
            format!("git can't list what changed from {base} to {tip} (exit {code})"),
        ));
    }
    Ok(out
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(|n| String::from_utf8_lossy(n).into_owned())
        .collect())
}
