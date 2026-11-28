//! Worktree reads: discovery against plain `git rev-parse` and `git
//! worktree list`, `tracked` against `git diff`, `ls-files` and `ls-tree`,
//! and `checkout_paths` against `git status --porcelain`.

use std::path::{Path, PathBuf};

use super::corpus::{Corpus, Repo};
use super::probe::{Outcome, Report, lossless, observe, observe_answer};
use super::scrub::Home;

pub const CLAIMS: &[&str] = &[
    "lib::common_dir",
    "lib::toplevel",
    "lib::worktrees",
    "plumbing::checked_out_branches",
    "status::tracked",
    "discover::worktree_in_common",
];

pub const STATUS_CLAIMS: &[&str] = &["hand_edits::checkout_paths", "status::walk::walk"];

fn canon(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    lossless(
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .as_os_str()
            .as_bytes(),
    )
}

fn path_answer(r: std::io::Result<PathBuf>) -> Outcome {
    Outcome::from_result(r, |p| Outcome::Value(canon(&p)))
}

pub fn run(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        let dir = repo.dir();

        let ours = observe_answer(|| path_answer(mdkg_git::common_dir(dir)));

        report.recorded("lib::common_dir", repo, "common dir", ours);
        let ours = observe_answer(|| path_answer(mdkg_git::toplevel(dir)));

        report.recorded("lib::toplevel", repo, "top", ours);
        in_common(corpus, repo, report);
        let ours = observe_answer(|| {
            Outcome::from_result(mdkg_git::worktrees(dir), |v| {
                Outcome::Value(v.iter().map(|p| canon(p)).collect::<Vec<_>>().join("\n"))
            })
        });

        report.recorded("lib::worktrees", repo, "worktrees", ours);

        let ours = observe(
            || match mdkg_git::plumbing::checked_out_branches(&repo.common) {
                Ok(Some(mut v)) => {
                    v.sort();
                    Some(Outcome::Value(v.join("\n")))
                }
                Ok(None) => None,
                Err(e) => Some(Outcome::Refused(e.to_string())),
            },
        );

        report.recorded("plumbing::checked_out_branches", repo, "branches", ours);
        tracked(repo, report);
    }
    tracked_intent_to_add(corpus, report);
}

/// `worktree_in_common` against `rev-parse --show-toplevel` when git's
/// common folder is the one asked about (none for a bare repository), and
/// none when another repository's common folder is asked about. It never
/// starts git.
fn in_common(corpus: &Corpus, repo: &Repo, report: &mut Report) {
    let dir = repo.dir();

    let ours_for = |common: &Path| {
        observe_answer(|| {
            Outcome::from_result(
                std::fs::canonicalize(common)
                    .and_then(|c| mdkg_git::discover::worktree_in_common(dir, &c)),
                |top| top.map_or(Outcome::Absent, |p| Outcome::Value(canon(&p))),
            )
        })
    };

    report.recorded(
        "discover::worktree_in_common",
        repo,
        "its common",
        ours_for(&repo.common),
    );
    let own = canon(&repo.common);
    if let Some(other) = corpus.repos.iter().find(|r| canon(&r.common) != own) {
        report.recorded(
            "discover::worktree_in_common",
            repo,
            "another common",
            ours_for(&other.common),
        );
    }
}

fn tracked(repo: &Repo, report: &mut Report) {
    let ours = observe(|| read_tracked(repo.dir()));
    // Layouts its index reader doesn't read (its module's list) go to git.

    report.recorded("status::tracked", repo, "tracked", ours);
}

/// `tracked` of the checkout at `dir`, shown as a recorded answer; `None`
/// for a layout it leaves to its caller.
fn read_tracked(dir: &Path) -> Option<Outcome> {
    let checkout = match mdkg_git::checked_worktree(dir) {
        Ok(checkout) => checkout,
        Err(e) => return Some(Outcome::Refused(e.to_string())),
    };
    let read = mdkg_git::tracked(
        &checkout,
        mdkg_git::Conversion::Exact,
        &mdkg_git::Budget::DEFAULT,
    );
    match read {
        Ok(t) => {
            use std::os::unix::ffi::OsStrExt as _;
            let show = |v: &[PathBuf]| {
                let mut v: Vec<String> = v
                    .iter()
                    .map(|p| format!("{:?}", lossless(p.as_os_str().as_bytes())))
                    .collect();
                v.sort();
                v.dedup();
                v.join(" ")
            };
            Some(Outcome::Value(format!(
                "staged: {}\nunstaged: {}\nflagged: {}\nhead: {}\ncached: {}",
                show(&t.staged),
                show(&t.unstaged),
                show(&t.flagged),
                show(&t.head),
                show(&t.cached)
            )))
        }
        Err(mdkg_git::Refusal::Unanswered { .. }) => None,
        Err(e) => Some(Outcome::Refused(e.to_string())),
    }
}

/// An intent-to-add entry, as git answers it (CHANGES-A R2): `plain` with
/// `ita.md` written and the index `git add -N ita.md` left
/// (fixtures/intent-to-add.index, captured once from Git 2.50.1). The
/// entry is unstaged, never staged; the index's other entries' stat data
/// is the capture's, so their files are hashed and compared.
fn tracked_intent_to_add(corpus: &Corpus, report: &mut Report) {
    let plain = corpus
        .repos
        .iter()
        .find(|r| r.name == "plain")
        .expect("the plain repository");
    let copy = plain.copy("ita");
    let top = copy.repo.dir();
    std::fs::write(top.join("ita.md"), "ita\n").expect("the intent-to-add file");
    std::fs::write(
        copy.repo.git_dir.join("index"),
        include_bytes!("fixtures/intent-to-add.index"),
    )
    .expect("the captured index");
    let ours = observe(|| read_tracked(top));
    report.recorded(
        "status::tracked",
        &copy.repo,
        "tracked: intent-to-add",
        ours,
    );
}

pub(super) const PATH_SETS: &[&[&str]] = &[
    &["sub"],
    &["a.md"],
    &["sub", "new.txt"],
    &["x.log"],
    &["notes"],
    &["nested"],
    &["nested/y.md"],
    &["nested/deep"],
    &["real"],
    &["dir"],
    &["."],
];

pub fn run_status(corpus: &Corpus, report: &mut Report, home: Home) {
    for repo in &corpus.repos {
        for paths in PATH_SETS {
            let owned: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
            let ours = observe(
                || match mdkg_git::hand_edits::checkout_paths(repo.dir(), &owned) {
                    Ok(Some(v)) => {
                        let mut v: Vec<String> = v.iter().map(|p| lossless(p.as_bytes())).collect();
                        v.sort();
                        Some(Outcome::Value(v.join("\n")))
                    }
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                },
            );
            // A path that isn't plain goes to git, and so does refs gix
            // can't read; other layouts its index reader can't compare may.

            report.recorded(
                "hand_edits::checkout_paths",
                repo,
                &format!("{}: {}", home.name(), paths.join(",")),
                ours,
            );
            walked(repo, report, home, paths);
        }
    }
}

/// Where `rel` sits against `paths`, as a caller of the walk matches
/// them: `.` is everything.
fn place(paths: &[&str], rel: &Path) -> mdkg_git::Place {
    let mut out = mdkg_git::Place::Outside;
    for p in paths {
        let p = Path::new(p);
        if p == Path::new(".") || rel.starts_with(p) {
            return mdkg_git::Place::Under;
        }
        if p.starts_with(rel) {
            out = mdkg_git::Place::Above;
        }
    }
    out
}

/// The walk (`walk::walk`) against `git status --porcelain=v1 -z
/// --untracked-files=all --ignored -- <paths>`: whether it names a file
/// (not a folder) as untracked or ignored. A file or link the walk finds
/// untracked or ignored under the paths is one git names; a nested
/// repository is a folder to git; an ignored folder, which the walk never
/// reads, is one git names a file in only when it holds one, so it is
/// left to the caller (`None`). A row recorded before the walk (as
/// `status::unlisted`, the loop it replaced) asked the same question.
fn walked(repo: &Repo, report: &mut Report, home: Home, paths: &[&str]) {
    use mdkg_git::Place;
    use mdkg_git::walk::Class;
    use mdkg_git::walk::{Anchor, CHECKOUT_CLASSES, Excludes, Walk};
    let label = format!("{}: {}", home.name(), paths.join(","));
    let checkout = mdkg_git::checked_worktree(repo.dir()).ok();
    let read = checkout.as_ref().map(|checkout| {
        mdkg_git::tracked(
            checkout,
            mdkg_git::Conversion::Exact,
            &mdkg_git::Budget::DEFAULT,
        )
    });
    let (Some(checkout), Some(Ok(_))) = (checkout, read) else {
        report.exclude(
            "status::walk::walk",
            repo,
            &label,
            "tracked leaves this worktree to git: there's no index list to give unlisted",
        );
        return;
    };
    let ours = observe(|| {
        let scope = |rel: &Path| place(paths, rel);
        let how = Walk {
            scope: &scope,
            want: CHECKOUT_CLASSES,
            excludes: Excludes::Refuse,
        };
        let (mut file, mut folder) = (false, false);
        let walked = mdkg_git::walk::walk(
            Anchor::Checkout(&checkout),
            &how,
            &mdkg_git::Budget::DEFAULT,
            &mut |entry| {
                match (entry.place, entry.class) {
                    (Place::Under, Class::Untracked | Class::Ignored) => {
                        file = true;
                        return std::ops::ControlFlow::Break(());
                    }
                    (Place::Under, Class::IgnoredFolder) => folder = true,
                    _ => {}
                }
                std::ops::ControlFlow::Continue(())
            },
        );
        match walked {
            Ok(_) if file => Some(Outcome::Value("true".to_owned())),
            Ok(_) if folder => None,
            Ok(_) => Some(Outcome::Value("false".to_owned())),
            Err(mdkg_git::Refusal::Unanswered { .. }) => None,
            Err(e) => Some(Outcome::Refused(e.to_string())),
        }
    });

    report.recorded("status::walk::walk", repo, &label, ours);
}
