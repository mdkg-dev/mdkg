//! The git fallbacks main's primitives take on ordinary repositories, for
//! the cases their module lists leave to git. A probe of an ordinary
//! repository is declared in process unless its case code declares a
//! fallback (a reftable, a shallow or grafted history, a name that
//! resolves to no commit) or a row here does: a primitive that starts
//! deferring a case declared in process fails, and so does a row's probe
//! that answers in process (its fallback was dropped: delete the row).
//! A row no probe reaches fails too.
//!
//! `repo` or `label` `*` names every repository or every probe of the
//! primitive, never both.

pub struct Fallback {
    pub primitive: &'static str,
    pub repo: &'static str,
    pub label: &'static str,
    /// Why git answers this case.
    pub why: &'static str,
    /// Repositories a `*` row leaves out, each answered in process.
    pub except: &'static [&'static str],
}

const fn row(
    primitive: &'static str,
    repo: &'static str,
    label: &'static str,
    why: &'static str,
) -> Fallback {
    Fallback {
        primitive,
        repo,
        label,
        why,
        except: &[],
    }
}

/// A missing object refuses the root diff in process.
const NOT_MISSING_OBJECT: &[&str] = &["missing-object"];
/// `history::read` answers the root diff of a commit it lacks too.
const NOT_READ: &[&str] = &["missing-object", "nonutf8-head", "unborn"];

const SYMREF: &str = "plumbing::answer reads no symbolic-ref itself";
const ROOT_DIFF: &str = "a root commit's diff (diff-tree --root) is left to git";
const UNBORN_REFS: &str = "an unborn or chained HEAD's branch listing is left to git";
const UNBORN_MAIN: &str = "a ref that names no commit is left to git";
const BIG_CONFIG: &str = "a config over 1 MiB is read by git (the own-config reader's cap) (reason from module docs, not traced)";
const NONUTF8_CONFIG: &str =
    "a config value that isn't UTF-8 is read by git (reason from module docs, not traced)";
const GITLINK: &str = "an index holding a gitlink is left to git (its index reader's list) (reason from module docs, not traced)";

/// Observed at main ed4bd9c22 (GITCONFIGW, HOOKCACHE).
const INCLUDE: &str = "a config that includes another file is read by git (reason from module \
     docs, not traced)";
const WALK_INCLUDE: &str = "a config that includes another file refuses the walk, which reads \
     no include (status/walk.rs's module docs)";
const NONUTF8_HEAD: &str = "a HEAD naming a non-UTF-8 branch is left to git (reason from \
     module docs, not traced)";

const CR: &str = "a named file holding a carriage return is left to git (core.autocrlf may \
     convert it; commit.rs's module docs)";

pub const FALLBACKS: &[Fallback] = &[
    // A HEAD naming a non-UTF-8 branch refuses, in process, before any
    // file is read (KCOMMITCAS F6): no fallback there.
    Fallback {
        except: &["nonutf8-head"],
        ..row(
            "commit::commit_at",
            "*",
            "a.md and a sub/b.md with a CR",
            CR,
        )
    },
    row(
        "hand_edits::checkout_paths",
        "excludes-include",
        "*",
        INCLUDE,
    ),
    // The isolated read doesn't follow an include, which could set an
    // excludes file: `Excludes::Refuse` refuses it (1a04 review 1 F5).
    row("status::walk::walk", "excludes-include", "*", WALK_INCLUDE),
    row("refs::symbolic_ref", "nonutf8-head", "HEAD", NONUTF8_HEAD),
    row("plumbing::answer", "*", "symbolic-ref -q HEAD", SYMREF),
    Fallback {
        except: NOT_MISSING_OBJECT,
        ..row(
            "plumbing::answer",
            "*",
            "diff-tree --ignore-submodules=none -r --no-commit-id --no-renames --name-only -z \
             --root <head>",
            ROOT_DIFF,
        )
    },
    Fallback {
        except: NOT_READ,
        ..row(
            "history::read",
            "*",
            "diff-tree --ignore-submodules=none -r --no-commit-id --no-renames --name-only -z \
             --root <head>",
            ROOT_DIFF,
        )
    },
    row(
        "plumbing::answer",
        "chained-head",
        "for-each-ref --format=%(refname)%00%(objectname) refs/heads/",
        UNBORN_REFS,
    ),
    row(
        "plumbing::answer",
        "unborn",
        "for-each-ref --format=%(refname)%00%(objectname) refs/heads/",
        UNBORN_REFS,
    ),
    row(
        "plumbing::answer",
        "unborn",
        "rev-list --end-of-options refs/heads/main",
        UNBORN_MAIN,
    ),
    row(
        "plumbing::answer",
        "unborn",
        "rev-list --walk-reflogs --max-count=2 --end-of-options refs/heads/main",
        UNBORN_MAIN,
    ),
    // Worktree reads.
    row("hand_edits::checkout_paths", "gitlink", "*", GITLINK),
    row("status::tracked", "gitlink", "*", GITLINK),
    row("commit::commit_at", "gitlink", "*", GITLINK),
    row("commit::commit_at", "big-config", "*", BIG_CONFIG),
    row("commit::commit_at", "nonutf8-config", "*", NONUTF8_CONFIG),
    // Each home variant's probe of the folder `sub`.
    row(
        "hand_edits::checkout_paths",
        "nonutf8-config",
        "plain: sub",
        NONUTF8_CONFIG,
    ),
    row(
        "hand_edits::checkout_paths",
        "nonutf8-config",
        "global: sub",
        NONUTF8_CONFIG,
    ),
    row(
        "hand_edits::checkout_paths",
        "nonutf8-config",
        "xdg: sub",
        NONUTF8_CONFIG,
    ),
    row(
        "hand_edits::checkout_paths",
        "nonutf8-config",
        "system: sub",
        NONUTF8_CONFIG,
    ),
    row(
        "hand_edits::checkout_paths",
        "nonutf8-config",
        "command: sub",
        NONUTF8_CONFIG,
    ),
    row(
        "history::blobs_under",
        "big-config",
        "refs/heads/main sub",
        BIG_CONFIG,
    ),
    row(
        "history::blobs_under",
        "nonutf8-config",
        "refs/heads/main sub",
        NONUTF8_CONFIG,
    ),
    // Discovery reads the config through git when its own reader refuses it.
    row("lib::common_dir", "big-config", "common dir", BIG_CONFIG),
    row(
        "lib::common_dir",
        "nonutf8-config",
        "common dir",
        NONUTF8_CONFIG,
    ),
    row("lib::toplevel", "big-config", "top", BIG_CONFIG),
    row("lib::toplevel", "nonutf8-config", "top", NONUTF8_CONFIG),
    row("lib::worktrees", "big-config", "worktrees", BIG_CONFIG),
];

/// The row declaring a fallback for this probe, if any.
pub fn find(primitive: &str, repo: &str, label: &str) -> Option<&'static Fallback> {
    FALLBACKS.iter().find(|f| {
        f.primitive == primitive
            && (f.repo == repo || (f.repo == "*" && !f.except.contains(&repo)))
            && (f.label == label || f.label == "*")
    })
}

/// Fails on a row naming a primitive no parity test claims, a repository
/// that isn't a corpus specification, or every probe of a primitive.
pub fn check_rows(claims: &[&[&str]], specs: &[&str]) {
    let mut bad = Vec::new();
    for f in FALLBACKS {
        if !claims.iter().any(|c| c.contains(&f.primitive)) {
            bad.push(format!(
                "{} | {}: no parity test claims it",
                f.primitive, f.label
            ));
        }
        if f.repo != "*" && !specs.contains(&f.repo) {
            bad.push(format!(
                "{} | {}: no corpus specification {}",
                f.primitive, f.label, f.repo
            ));
        }
        if let Some(e) = f.except.iter().find(|e| !specs.contains(e)) {
            bad.push(format!(
                "{} | {}: no corpus specification {e}",
                f.primitive, f.label
            ));
        }
        if f.repo == "*" && f.label == "*" {
            bad.push(format!("{}: a row may not name every probe", f.primitive));
        }
    }
    assert!(bad.is_empty(), "bad fallback rows:\n{}", bad.join("\n"));
}
