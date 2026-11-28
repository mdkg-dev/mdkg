//! The path-limited checkout and history reads used to report graph hand edits.
//! Every input names the already checked repository; no ambient environment is read.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

use crate::{failure, history, objects};

/// `git rev-list --max-count=<limit> base..head -- paths`, including git's
/// default path simplification: a merge TREESAME to a parent follows just
/// that parent and is omitted. Unsupported history/ref layouts return None.
pub fn path_history(
    common: &Path,
    base: &str,
    head: &str,
    paths: &[String],
    limit: usize,
) -> io::Result<Option<Vec<String>>> {
    let range = format!("{base}..{head}");
    let Some(listed) = history::read(common, &["rev-list", "--end-of-options", &range])? else {
        return Ok(None);
    };
    if !listed.success() {
        return Err(failure("can't read graph hand-edit history"));
    }
    let Some(repo) = objects::repo_at_common(common)? else {
        return Ok(None);
    };
    let ids: Vec<_> = listed
        .stdout
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty())
        .map(|s| gix::ObjectId::from_hex(s).map_err(error))
        .collect::<io::Result<_>>()?;
    let allowed: HashSet<_> = ids.iter().copied().collect();
    let Some(resolved) = history::read(
        common,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{head}^{{commit}}"),
        ],
    )?
    else {
        return Ok(None);
    };
    if !resolved.success() {
        return Err(failure("can't resolve graph hand-edit history tip"));
    }
    let head = gix::ObjectId::from_hex(resolved.stdout.trim_ascii()).map_err(error)?;
    let mut pending = vec![head];
    let mut reached = HashSet::new();
    let mut included = HashSet::new();
    let mut trees = HashMap::new();
    while let Some(id) = pending.pop() {
        if !allowed.contains(&id) || !reached.insert(id) {
            continue;
        }
        let commit = repo.find_commit(id).map_err(error)?;
        let parents: Vec<_> = commit.parent_ids().map(gix::Id::detach).collect();
        let here = selected(&repo, id, paths, &mut trees)?;
        let mut same = None;
        for parent in &parents {
            if selected(&repo, *parent, paths, &mut trees)? == here {
                same = Some(*parent);
                break;
            }
        }
        if let Some(parent) = same {
            pending.push(parent);
        } else {
            if !parents.is_empty() || here.iter().any(Option::is_some) {
                included.insert(id);
            }
            pending.extend(parents);
        }
    }
    Ok(Some(
        ids.into_iter()
            .filter(|id| included.contains(id))
            .take(limit)
            .map(|id| id.to_string())
            .collect(),
    ))
}

type Selected = Vec<Option<(gix::objs::tree::EntryMode, gix::ObjectId)>>;

fn selected(
    repo: &gix::Repository,
    id: gix::ObjectId,
    paths: &[String],
    memo: &mut HashMap<gix::ObjectId, Selected>,
) -> io::Result<Selected> {
    if let Some(found) = memo.get(&id) {
        return Ok(found.clone());
    }
    let tree = repo.find_commit(id).map_err(error)?.tree().map_err(error)?;
    let found = paths
        .iter()
        .map(|path| {
            tree.lookup_entry_by_path(path)
                .map_err(error)
                .map(|entry| entry.map(|e| (e.mode(), e.object_id())))
        })
        .collect::<io::Result<Selected>>()?;
    memo.insert(id, found.clone());
    Ok(found)
}

fn error(error: impl std::fmt::Display) -> io::Error {
    failure(format!("can't read graph hand edits: {error}"))
}

/// Paths from `git status --porcelain=v1 -z --untracked-files=all -- paths`.
/// Tracked changes use the shared index reader; untracked files use gix's
/// ignore grammar and only walk the requested folders. Layouts the shared
/// index reader cannot compare faithfully return None for the git fallback.
pub fn checkout_paths(dir: &Path, paths: &[String]) -> io::Result<Option<Vec<String>>> {
    use std::os::unix::ffi::OsStrExt as _;
    let checkout = crate::checkout_for(dir)?;
    let Some(repo) = objects::repo_for(&checkout)? else {
        return Ok(None);
    };
    // A budget refusal is an error: it never escapes through git.
    let tracked = match crate::tracked(&checkout, crate::Conversion::Exact, &crate::Budget::DEFAULT)
    {
        Ok(tracked) => tracked,
        Err(crate::Refusal::Unanswered { .. }) => return Ok(None),
        Err(refused) => return Err(refused.into()),
    };
    // Porcelain's rename pairing can change both names. Leave those cases
    // to git until the shared index reader exposes its rename pairing.
    if tracked.staged.iter().any(|p| !tracked.head.contains(p))
        && tracked.staged.iter().any(|p| !tracked.cached.contains(p))
    {
        return Ok(None);
    }
    let selected = |p: &Path| paths.iter().any(|prefix| p.starts_with(prefix));
    let changed: std::collections::BTreeSet<_> = tracked
        .staged
        .iter()
        .chain(&tracked.unstaged)
        .filter(|p| selected(p))
        .cloned()
        .collect();
    // An include in the repository's own config may set
    // `core.excludesFile` where this reader doesn't look: git lists those.
    if own_config_includes(&checkout)? {
        return Ok(None);
    }
    let excludes = repo.config_snapshot().string("core.excludesFile");
    let excludes = excludes
        .as_deref()
        .map(|p| std::path::PathBuf::from(std::ffi::OsStr::from_bytes(p)));
    // Tilde expansion belongs to explicit interface settings, never HOME.
    if excludes
        .as_ref()
        .is_some_and(|p| p.as_os_str().as_bytes().starts_with(b"~"))
    {
        return Ok(None);
    }
    let excludes = excludes.map(|p| {
        if p.is_absolute() {
            p
        } else {
            checkout.top.join(p)
        }
    });
    if paths.iter().any(|path| {
        Path::new(path)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    }) {
        return Ok(None);
    }
    let Some(untracked) = untracked(&checkout, paths, excludes.as_deref())? else {
        return Ok(None);
    };
    Ok(Some(
        changed
            .into_iter()
            .chain(untracked)
            .map(|p| String::from_utf8_lossy(p.as_os_str().as_bytes()).into_owned())
            .collect(),
    ))
}

/// The walk's budget: the kernel's, with room for the large ignore files
/// this reader always read whole (a refusal past it, never a prefix read
/// as the whole file).
const BUDGET: crate::Budget = crate::Budget {
    rule_bytes: 64 << 20,
    ..crate::Budget::DEFAULT
};

/// The untracked files at or under `paths`, as `git status
/// --untracked-files=all -- <paths>` lists them, from the one checkout
/// walker ([`crate::walk`]) with the excludes file `excludes` read as git
/// reads it. `None` for what this leaves to git: a nested repository at or
/// under a path asked about, which git lists as one folder, and a layout
/// the walk doesn't read. A walk past its budget is an error: it never
/// escapes through git.
fn untracked(
    checkout: &crate::Checkout,
    paths: &[String],
    excludes: Option<&Path>,
) -> io::Result<Option<std::collections::BTreeSet<std::path::PathBuf>>> {
    use crate::walk::{Anchor, Class, Excludes, Walk};
    let place = |rel: &Path| {
        let mut out = crate::Place::Outside;
        for p in paths {
            let p = Path::new(p);
            if rel.starts_with(p) {
                return crate::Place::Under;
            }
            if p.starts_with(rel) {
                out = crate::Place::Above;
            }
        }
        out
    };
    let how = Walk {
        scope: &place,
        want: &[Class::Untracked, Class::Nested],
        excludes: Excludes::Read(excludes),
    };
    let mut found = std::collections::BTreeSet::new();
    let mut nested = false;
    let walked = crate::walk::walk(Anchor::Checkout(checkout), &how, &BUDGET, &mut |entry| {
        match (entry.class, entry.place) {
            (Class::Nested, crate::Place::Under) => {
                nested = true;
                return std::ops::ControlFlow::Break(());
            }
            (Class::Untracked, _) => {
                found.insert(entry.path.to_path_buf());
            }
            _ => {}
        }
        std::ops::ControlFlow::Continue(())
    });
    match walked {
        Ok(_) if nested => Ok(None),
        Ok(_) => Ok(Some(found)),
        Err(crate::Refusal::Unanswered { .. }) => Ok(None),
        Err(refused) => Err(refused.into()),
    }
}

/// Whether the repository's own config (the common config, and the
/// worktree's `config.worktree`) has an `include` or `includeIf`, which
/// could name config this reader's exclude set doesn't read.
fn own_config_includes(checkout: &crate::Checkout) -> io::Result<bool> {
    let included = |key: &String| key.starts_with("include.") || key.starts_with("includeif.");
    if crate::own_config_keys(&checkout.common)?
        .iter()
        .any(included)
    {
        return Ok(true);
    }
    let file = checkout.git_dir.join("config.worktree");
    const CAP: u64 = 1 << 20;
    match std::fs::symlink_metadata(&file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        // A worktree config this reader can't take whole as a plain file
        // may hold anything: git reads it.
        Ok(m) if m.is_file() && m.len() <= CAP => {
            let Ok(bytes) = crate::read_capped(&file, CAP) else {
                return Ok(true);
            };
            let Ok(list) = crate::parse_config_snapshot(&checkout.git_dir, &bytes) else {
                return Ok(true);
            };
            Ok(list
                .split(|b| *b == 0)
                .any(|entry| entry.starts_with(b"include.") || entry.starts_with(b"includeif.")))
        }
        _ => Ok(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-11-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-11-01T00:00:00Z")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    fn fixture(format: &str) -> Fixture {
        let path = std::env::temp_dir().join(format!(
            "mdkg-hand-edits-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(path.join(".mdkg")).unwrap();
        let fx = Fixture(path);
        git(
            &fx.0,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={format}"),
            ],
        );
        std::fs::write(fx.0.join(".mdkg/node.md"), "base\n").unwrap();
        std::fs::write(fx.0.join("code"), "base\n").unwrap();
        git(&fx.0, &["add", "."]);
        git(&fx.0, &["commit", "-qm", "base"]);
        fx
    }
    fn same(fx: &Fixture, base: &str, head: &str) {
        let paths = vec![".mdkg".to_owned()];
        for limit in [0, 1, 2, 20] {
            let expected = git(
                &fx.0,
                &[
                    "rev-list",
                    &format!("--max-count={limit}"),
                    &format!("{base}..{head}"),
                    "--",
                    ".mdkg",
                ],
            );
            let before = crate::git_runs();
            let ours = path_history(&fx.0.join(".git"), base, head, &paths, limit)
                .unwrap()
                .unwrap();
            assert_eq!(crate::git_runs(), before, "history started git");
            assert_eq!(ours.join("\n"), expected, "{base}..{head} limit{limit}");
        }
    }
    #[test]
    fn path_history_matches_gits_treesame_pruning_and_order() {
        for format in ["sha1", "sha256"] {
            let fx = fixture(format);
            let base = git(&fx.0, &["rev-parse", "HEAD"]);
            git(&fx.0, &["switch", "-qc", "graph"]);
            std::fs::write(fx.0.join(".mdkg/node.md"), "side\n").unwrap();
            git(&fx.0, &["commit", "-qam", "side graph"]);
            let side = git(&fx.0, &["rev-parse", "HEAD"]);
            git(&fx.0, &["switch", "-q", "main"]);
            std::fs::write(fx.0.join("code"), "main\n").unwrap();
            git(&fx.0, &["commit", "-qam", "main code"]);
            git(&fx.0, &["merge", "-qm", "merge graph", "--no-ff", "graph"]);
            let simple = git(&fx.0, &["rev-parse", "HEAD"]);
            same(&fx, &base, &simple); // merge matches the graph parent only
            same(&fx, &side, &simple); // matching parent is excluded by the range
            git(&fx.0, &["switch", "-qc", "second"]);
            std::fs::write(fx.0.join(".mdkg/side.md"), "side\n").unwrap();
            git(&fx.0, &["add", "."]);
            git(&fx.0, &["commit", "-qm", "second graph"]);
            git(&fx.0, &["switch", "-q", "main"]);
            std::fs::write(fx.0.join(".mdkg/main.md"), "main\n").unwrap();
            git(&fx.0, &["add", "."]);
            git(&fx.0, &["commit", "-qm", "main graph"]);
            git(
                &fx.0,
                &["merge", "-qm", "both graph parents", "--no-ff", "second"],
            );
            let both = git(&fx.0, &["rev-parse", "HEAD"]);
            same(&fx, &base, &both); // merge differs from both parents
            same(&fx, &simple, &both);
            std::fs::write(fx.0.join(".git/shallow"), format!("{base}\n")).unwrap();
            assert!(
                path_history(&fx.0.join(".git"), &base, &both, &[".mdkg".into()], 20)
                    .unwrap()
                    .is_none()
            );
        }
    }
    #[test]
    fn checkout_paths_match_git_with_nested_ignores_and_untracked_files() {
        for format in ["sha1", "sha256"] {
            let fx = fixture(format);
            std::fs::write(fx.0.join(".gitignore"), "*.tmp\nblocked/\n").unwrap();
            std::fs::write(fx.0.join(".git/info/exclude"), "*.local\n").unwrap();
            std::fs::create_dir_all(fx.0.join(".mdkg/sub")).unwrap();
            std::fs::create_dir_all(fx.0.join(".mdkg/blocked")).unwrap();
            std::fs::write(fx.0.join(".mdkg/.gitignore"), "*.cache\n!keep.cache\n").unwrap();
            std::fs::write(fx.0.join(".mdkg/sub/.gitignore"), "private*\n").unwrap();
            for name in [
                "new.md",
                "skip.tmp",
                "skip.local",
                "skip.cache",
                "keep.cache",
                "sub/public.md",
                "sub/private.md",
                "blocked/skip.md",
                "space name.md",
            ] {
                std::fs::write(fx.0.join(".mdkg").join(name), name).unwrap();
            }
            std::fs::write(fx.0.join(".mdkg/node.md"), "changed\n").unwrap();
            std::fs::write(fx.0.join("code"), "outside graph\n").unwrap();
            git(&fx.0, &["add", ".mdkg/sub/public.md"]);
            let expected = Command::new("git")
                .args([
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--",
                    ".mdkg",
                ])
                .current_dir(&fx.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(expected.status.success());
            let expected: Vec<_> = expected
                .stdout
                .split(|b| *b == 0)
                .filter(|s| s.len() > 3)
                .map(|s| String::from_utf8_lossy(&s[3..]).into_owned())
                .collect();
            let before = crate::git_runs();
            let ours = checkout_paths(&fx.0, &[".mdkg".into()]).unwrap().unwrap();
            assert_eq!(crate::git_runs(), before, "checkout read started git");
            assert_eq!(ours, expected, "{format}");
        }
    }

    #[test]
    fn checkout_paths_match_git_when_a_large_ignore_file_ends_with_a_negation() {
        for format in ["sha1", "sha256"] {
            for nested in [false, true] {
                let fx = fixture(format);
                let (ignore, negation) = if nested {
                    (".mdkg/.gitignore", "!late.md\n")
                } else {
                    (".gitignore", "!.mdkg/late.md\n")
                };
                let rules = format!("*.md\n{}{negation}", "# padding\n".repeat(1 << 17));
                assert!(rules.len() > 1 << 20);
                std::fs::write(fx.0.join(ignore), rules).unwrap();
                std::fs::write(fx.0.join(".mdkg/late.md"), "visible\n").unwrap();
                std::fs::write(fx.0.join(".mdkg/ignored.md"), "ignored\n").unwrap();
                let expected = git(
                    &fx.0,
                    &[
                        "status",
                        "--porcelain=v1",
                        "--untracked-files=all",
                        "--",
                        ".mdkg",
                    ],
                );
                let expected: Vec<_> = expected
                    .lines()
                    .map(|line| line.strip_prefix("?? ").unwrap().to_owned())
                    .collect();
                assert!(expected.iter().any(|path| path == ".mdkg/late.md"));
                let before = crate::git_runs();
                let ours = checkout_paths(&fx.0, &[".mdkg".into()]).unwrap().unwrap();
                assert_eq!(crate::git_runs(), before, "checkout read started git");
                assert_eq!(ours, expected, "{format}, nested={nested}");
            }
        }
    }

    /// git's `status -z --untracked-files=all -- <paths>` names, as the
    /// readers' callers parse them.
    fn status_names(dir: &Path, paths: &[&str]) -> Vec<String> {
        let out = Command::new("git")
            .args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--",
            ])
            .args(paths)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
            .split(|b| *b == 0)
            .filter(|s| s.len() > 3)
            .map(|s| String::from_utf8_lossy(&s[3..]).into_owned())
            .collect()
    }

    /// A graph folder under a symbolic link (`nested` leads outside the
    /// checkout) lists nothing beyond the link, as git's status doesn't
    /// follow it, and the link itself as git does when it's the folder
    /// named (GITSPAWNS-DOCTOR F1).
    #[test]
    fn checkout_paths_never_walk_through_a_symbolic_link() {
        for format in ["sha1", "sha256"] {
            let fx = fixture(format);
            let outside = Fixture(fx.0.with_extension("outside"));
            std::fs::create_dir_all(outside.0.join(".mdkg/deep")).unwrap();
            std::fs::write(outside.0.join(".mdkg/secret.md"), "outside\n").unwrap();
            std::fs::write(outside.0.join(".mdkg/deep/more.md"), "outside\n").unwrap();
            std::os::unix::fs::symlink(&outside.0, fx.0.join("nested")).unwrap();
            std::os::unix::fs::symlink(outside.0.join(".mdkg"), fx.0.join("linked")).unwrap();
            for paths in [
                vec!["nested/.mdkg"],
                vec!["linked"],
                vec![".mdkg", "nested/.mdkg/deep"],
            ] {
                let expected = status_names(&fx.0, &paths);
                let owned: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
                let before = crate::git_runs();
                let ours = checkout_paths(&fx.0, &owned).unwrap().unwrap();
                assert_eq!(crate::git_runs(), before, "checkout read started git");
                assert_eq!(ours, expected, "{format} {paths:?}");
                assert!(
                    ours.iter()
                        .all(|p| !p.contains("secret") && !p.contains("more")),
                    "{ours:?}"
                );
            }
        }
    }

    /// A graph folder inside an untracked nested repository lists nothing,
    /// as git's status lists nothing of another repository's files
    /// (GITSPAWNS-DOCTOR F7).
    #[test]
    fn checkout_paths_never_walk_into_a_nested_repository() {
        for format in ["sha1", "sha256"] {
            let fx = fixture(format);
            let sub = fx.0.join("sub");
            std::fs::create_dir_all(sub.join(".mdkg/deep")).unwrap();
            git(&sub, &["init", "-q", "-b", "main"]);
            std::fs::write(sub.join(".mdkg/inner.md"), "inner\n").unwrap();
            std::fs::write(sub.join(".mdkg/deep/more.md"), "inner\n").unwrap();
            for paths in [vec!["sub/.mdkg"], vec![".mdkg", "sub/.mdkg/deep"]] {
                let expected = status_names(&fx.0, &paths);
                let owned: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
                let before = crate::git_runs();
                let ours = checkout_paths(&fx.0, &owned).unwrap().unwrap();
                assert_eq!(crate::git_runs(), before, "checkout read started git");
                assert_eq!(ours, expected, "{format} {paths:?}");
                assert!(ours.iter().all(|p| !p.starts_with("sub/")), "{ours:?}");
            }
        }
    }

    /// An include in the repository's own config may name the excludes
    /// file: the reader leaves the listing to git (GITSPAWNS-DOCTOR F4).
    #[test]
    fn checkout_paths_leave_an_included_excludes_file_to_git() {
        let fx = fixture("sha1");
        std::fs::write(fx.0.join("ignores"), "*.private\n").unwrap();
        std::fs::write(
            fx.0.join(".git/extra.config"),
            format!(
                "[core]\n\texcludesFile = {}\n",
                fx.0.join("ignores").display()
            ),
        )
        .unwrap();
        std::fs::write(fx.0.join(".mdkg/kept.private"), "x").unwrap();
        std::fs::write(fx.0.join(".mdkg/new.md"), "x").unwrap();
        let paths = vec![".mdkg".to_owned()];
        assert!(checkout_paths(&fx.0, &paths).unwrap().is_some(), "plain");
        git(&fx.0, &["config", "include.path", "extra.config"]);
        assert_eq!(status_names(&fx.0, &[".mdkg"]), vec![".mdkg/new.md"]);
        assert_eq!(checkout_paths(&fx.0, &paths).unwrap(), None, "include.path");
        git(&fx.0, &["config", "--unset", "include.path"]);
        git(
            &fx.0,
            &[
                "config",
                &format!("includeIf.gitdir:{}/.path", fx.0.display()),
                "extra.config",
            ],
        );
        assert_eq!(checkout_paths(&fx.0, &paths).unwrap(), None, "includeIf");
    }
}
