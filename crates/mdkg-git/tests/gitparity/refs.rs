//! Ref and tree-entry reads against `git rev-parse`, `symbolic-ref`,
//! `for-each-ref`, `ls-tree` and `cat-file`.

use super::corpus::{Corpus, Repo};
use super::inputs::Facts;
use super::probe::{Outcome, Report, observe_answer};

pub const REV_VERIFY_CLAIMS: &[&str] = &["refs::rev_verify"];

pub const CLAIMS: &[&str] = &[
    "refs::check_ref_format",
    "refs::commit_of",
    "refs::symbolic_ref",
    "refs::ref_exists",
    "refs::head",
    "lib::has_ref",
];

pub const TREE_CLAIMS: &[&str] = &["refs::tree_entry_kind", "refs::subtree", "refs::tree_files"];

/// Ref names every repository is asked about; most exist in some only.
const NAMES: &[&str] = &[
    "HEAD",
    "refs/heads/main",
    "main",
    "refs/tags/v1",
    "v1",
    "twin",
    "refs/heads/nope",
    "refs/heads/loose",
    "refs/remotes/origin/HEAD",
    "origin",
    "refs/heads/feature/attached@review",
    "refs/heads/alias",
    "refs/heads/dangle",
    "refs/heads/broken",
    "refs/heads/ghost",
    "refs/worktree/private",
    "refs/bisect/bad",
    "refs/tags/tree-tag",
    "refs/heads/a",
    "refs/heads/a/b",
];

fn specs(repo: &Repo, facts: &Facts) -> Vec<String> {
    let mut specs: Vec<String> = NAMES.iter().map(|s| (*s).to_owned()).collect();
    for base in ["HEAD", "refs/tags/v1", "v1", "refs/tags/tree-tag"] {
        specs.push(format!("{base}^{{commit}}"));
        specs.push(format!("{base}^{{tree}}"));
    }
    specs.extend([
        "HEAD~1".to_owned(),
        "HEAD:a.md".to_owned(),
        "HEAD:mod".to_owned(),
    ]);
    if let Some(head) = &facts.head {
        specs.push(head.clone());
        specs.push(head[..8].to_owned());
    }
    specs.push(repo.missing_oid());
    specs
}

/// The label a probe names an object id by, so a gap row reads the same
/// in every build.
fn shown(spec: &str, facts: &Facts, repo: &Repo) -> String {
    let mut s = spec.to_owned();
    if let Some(head) = &facts.head {
        s = s.replace(head.as_str(), "<head>");
        if s == head[..8] {
            s = "<head:8>".to_owned();
        }
    }
    s.replace(&repo.missing_oid(), "<missing>")
}

pub fn run_rev_verify(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        mdkg_git::checked_worktree(repo.dir()).ok();
        let facts = Facts::of(repo);

        for spec in specs(repo, &facts) {
            let label = shown(&spec, &facts, repo);
            let ours = observe_answer(|| {
                Outcome::from_result(mdkg_git::rev_verify(repo.dir(), &spec), Outcome::opt)
            });

            report.recorded("refs::rev_verify", repo, &label, ours);
        }
    }
}

pub fn run(corpus: &Corpus, report: &mut Report) {
    check_ref_format(corpus, report);
    for repo in &corpus.repos {
        mdkg_git::checked_worktree(repo.dir()).ok();

        for name in NAMES {
            let ours = observe_answer(|| {
                Outcome::from_result(mdkg_git::commit_of(repo.dir(), name), Outcome::Value)
            });

            report.recorded("refs::commit_of", repo, name, ours);
            // has_ref answers through a cache, refreshed for each probe.
            mdkg_git::fresh_reads();
            mdkg_git::checked_worktree(repo.dir()).ok();
            let ours =
                observe_answer(|| Outcome::Value(mdkg_git::has_ref(repo.dir(), name).to_string()));

            report.recorded("lib::has_ref", repo, name, ours);
        }
        for name in NAMES
            .iter()
            .filter(|n| **n == "HEAD" || n.starts_with("refs/"))
        {
            let ours = observe_answer(|| {
                Outcome::from_result(mdkg_git::symbolic_ref(repo.dir(), name), Outcome::opt)
            });

            report.recorded("refs::symbolic_ref", repo, name, ours);
        }
        for name in NAMES.iter().filter(|n| n.starts_with("refs/")) {
            let ours = observe_answer(|| {
                Outcome::from_result(mdkg_git::ref_exists(repo.dir(), name), |b| {
                    Outcome::Value(b.to_string())
                })
            });

            report.recorded("refs::ref_exists", repo, name, ours);
        }
        let ours = observe_answer(|| {
            Outcome::from_result(mdkg_git::head(repo.dir()), |(c, b)| {
                Outcome::Value(format!("{c} {b}"))
            })
        });

        report.recorded("refs::head", repo, "HEAD", ours);
    }
}

/// Names around each of git's ref-name rules.
const REF_FORMATS: &[&str] = &[
    "refs/heads/main",
    "refs/heads/feature/attached@review",
    "refs/heads/release{stable}",
    "heads/main",
    "main",
    "@",
    "refs/heads/@",
    "refs/heads/a..b",
    "refs/heads/a@{b",
    "refs/heads/.hidden",
    "refs/heads/x.lock",
    "refs/heads/x.lock/y",
    "refs/heads/x.",
    "refs/heads//x",
    "refs/heads/x/",
    "/refs/heads/x",
    "refs/heads/sp ace",
    "refs/heads/ti~lde",
    "refs/heads/ca^ret",
    "refs/heads/co:lon",
    "refs/heads/qu?estion",
    "refs/heads/st*ar",
    "refs/heads/br[acket",
    "refs/heads/back\\slash",
    "refs/heads/tab\there",
    "refs/heads/del\u{7f}",
    "refs/heads/caf\u{e9}",
    "refs/heads/-dash",
    "refs/heads/a.b",
    "refs/heads/end@",
];

fn check_ref_format(corpus: &Corpus, report: &mut Report) {
    let Some(repo) = corpus.repos.iter().find(|r| r.name == "plain") else {
        return;
    };
    for name in REF_FORMATS {
        let ours = observe_answer(|| Outcome::Value(mdkg_git::check_ref_format(name).to_string()));

        report.recorded(
            "refs::check_ref_format",
            repo,
            &name.escape_debug().to_string(),
            ours,
        );
    }
}

/// Literal paths asked about in each tree (UTF-8 ones only: these
/// primitives take `&str`).
const PATHS: &[&str] = &[
    "a.md",
    "sub",
    "sub/b.md",
    "sub/to-b",
    "sub/deep",
    "nope",
    "mod",
    "selfmod",
    "real",
    "gone.md",
    "dir",
    "dir/inner.md",
    "new\nline.md",
    "back\\slash.md",
    "-dash.md",
    "sp ace.md",
];

pub fn run_trees(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        mdkg_git::checked_worktree(repo.dir()).ok();
        let facts = Facts::of(repo);

        for commit in ["HEAD", "refs/heads/main"] {
            for path in PATHS {
                let label = format!("{commit} {}", path.escape_debug());

                let ours = observe_answer(|| {
                    Outcome::from_result(
                        mdkg_git::tree_entry_kind(repo.dir(), commit, path),
                        Outcome::opt,
                    )
                });
                report.recorded("refs::tree_entry_kind", repo, &label, ours);

                let ours = observe_answer(|| {
                    Outcome::from_result(mdkg_git::subtree(repo.dir(), commit, path), Outcome::opt)
                });
                report.recorded("refs::subtree", repo, &label, ours);
            }
        }
        let mut trees = vec![("HEAD^{tree}", facts.tree.clone())];
        if !repo.traits.bare
            && let Some(sub) = Facts::input(repo, "HEAD:sub")
        {
            trees.push(("HEAD:sub", Some(sub)));
        }
        for (label, tree) in trees {
            let tree = tree.unwrap_or_else(|| repo.missing_oid());
            let ours = observe_answer(|| {
                Outcome::from_result(mdkg_git::tree_files(repo.dir(), &tree), |files| {
                    Outcome::Value(
                        files
                            .iter()
                            .map(|f| format!("{:?} {} {:?}", f.kind, f.path, f.data))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                })
            });
            report.recorded("refs::tree_files", repo, label, ours);
        }
    }
}
