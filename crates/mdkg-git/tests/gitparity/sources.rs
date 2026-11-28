//! A source repository's in-process reads ([`mdkg_git::source::SourceRepo`])
//! against the git commands they replace, each in the ref context of the
//! folder it was opened from (a linked worktree's own refs are its own),
//! and its writes (`drop_ref`, `pin`, `ensure_bare`) on copies, against
//! `update-ref` and `init --bare`.

use std::path::Path;

use mdkg_git::source::{Bounds, Found, SourceRepo};

use super::corpus::{Corpus, Repo};
use super::hist::show_messages;
use super::inputs::Facts;
use super::probe::{Outcome, Report, lossless, observe, observe_answer};
use super::writes::state;

pub const CLAIMS: &[&str] = &[
    "source::SourceRepo::object_format",
    "source::SourceRepo::head_commit",
    "source::SourceRepo::resolve_commit",
    "source::SourceRepo::commit_message",
    "source::SourceRepo::range_messages",
    "source::SourceRepo::read",
    "source::SourceRepo::read_regular_file",
    "source::SourceRepo::versions",
];

/// [`run_names`]'s: names and history.
pub const NAME_CLAIMS: &[&str] = &[
    "source::SourceRepo::ref_commit",
    "source::SourceRepo::commits_with_prefix",
    "source::SourceRepo::literal_ref",
    "source::SourceRepo::commit_of_full",
    "source::SourceRepo::own_commits",
    "source::SourceRepo::code_main_ref",
    "source::SourceRepo::in_history_of",
    "source::SourceRepo::has_commit",
];

pub const WRITE_CLAIMS: &[&str] = &[
    "source::SourceRepo::drop_ref",
    "source::SourceRepo::pin",
    "source::ensure_bare",
];

fn fill(s: &str, repo: &Repo, facts: &Facts) -> String {
    let missing = repo.missing_oid();
    let id = |o: &Option<String>| o.clone().unwrap_or_else(|| missing.clone());
    s.replace("<head>", &id(&facts.head))
        .replace("<parent>", &id(&facts.parent))
        .replace("<side>", &id(&facts.side))
        .replace("<tag>", &id(&facts.tag))
        .replace("<tree>", &id(&facts.tree))
        .replace("<missing>", &missing)
}

fn rendered<T>(r: std::io::Result<T>, f: impl FnOnce(T) -> Outcome) -> Outcome {
    Outcome::from_result(r, f)
}

pub fn run(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        // A reftable repository's open refuses by contract: each probe
        // is that refusal, a permanent DECISION row in gaps.rs.
        let opened = SourceRepo::open(repo.dir());
        let facts = Facts::of(repo);

        // A repository it won't open: each read is that refusal.
        let with = |f: &dyn Fn(&SourceRepo) -> Outcome| match &opened {
            Ok(src) => f(src),
            Err(e) => Outcome::Refused(format!("open: {e}")),
        };
        let probe = |report: &mut Report,
                     primitive: &'static str,
                     label: &str,
                     ours: &dyn Fn(&SourceRepo) -> Outcome| {
            let observed = observe_answer(|| with(ours));
            report.recorded(primitive, repo, label, observed);
        };
        probe(
            report,
            "source::SourceRepo::object_format",
            "object format",
            &|s| Outcome::Value(s.object_format().to_owned()),
        );
        probe(report, "source::SourceRepo::head_commit", "HEAD", &|s| {
            rendered(s.head_commit(), Outcome::opt)
        });
        for name in [
            "HEAD",
            "HEAD~1",
            "main",
            "refs/heads/main",
            "v1",
            "refs/tags/v1",
            "<head>",
            "<tag>",
            "<tree>",
            "<missing>",
            "refs/heads/nope",
            "refs/worktree/private",
            "refs/heads/feature/attached@review",
        ] {
            let full = fill(name, repo, &facts);
            probe(report, "source::SourceRepo::resolve_commit", name, &|s| {
                rendered(s.resolve_commit(&full), Outcome::opt)
            });
        }
        for id in ["<head>", "<parent>", "<side>", "<missing>"] {
            let full = fill(id, repo, &facts);

            probe(report, "source::SourceRepo::commit_message", id, &|s| {
                rendered(s.commit_message(&full), |m| {
                    Outcome::Value(format!("{:?}", lossless(&m)))
                })
            });
        }
        ranges(repo, &facts, report, &opened);
        reads(repo, &facts, report, &opened);
    }
}

/// The source's name and history reads: a test of their own, so each
/// test's probes fit its time.
pub fn run_names(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        let opened = SourceRepo::open(repo.dir());
        let facts = Facts::of(repo);

        names(repo, &facts, report, &opened);
        history(repo, &facts, report, &opened);
    }
}

fn ranges(repo: &Repo, facts: &Facts, report: &mut Report, opened: &std::io::Result<SourceRepo>) {
    for (base, head) in [
        ("<parent>", "<head>"),
        ("<head>", "<head>"),
        ("refs/heads/side", "HEAD"),
        ("refs/heads/main", "refs/worktree/private"),
        ("<missing>", "<head>"),
    ] {
        let (b, h) = (fill(base, repo, facts), fill(head, repo, facts));

        let ours = observe(|| match opened {
            Ok(s) => match s.range_messages(&b, &h) {
                Ok(Some(v)) => Some(Outcome::Value(show_messages(&v))),
                Ok(None) => None,
                Err(e) => Some(Outcome::Refused(e.to_string())),
            },
            Err(e) => Some(Outcome::Refused(format!("open: {e}"))),
        });

        // `None`, as history::range_messages gives it: an end naming no
        // commit, or history git reads differently.

        report.recorded(
            "source::SourceRepo::range_messages",
            repo,
            &format!("{base}..{head}"),
            ours,
        );
    }
}

/// One file git lists: its path relative to the target, mode and bytes.
type GitFile = (String, String, Vec<u8>);

fn show_files(v: &[GitFile]) -> String {
    v.iter()
        .map(|(p, m, b)| format!("{p:?} {m} {:?}", lossless(b)))
        .collect::<Vec<_>>()
        .join("\n")
}

const BOUNDS: Bounds = Bounds {
    max_file_bytes: 1 << 20,
    max_total_bytes: 1 << 22,
    max_files: 10_000,
};

fn reads(repo: &Repo, facts: &Facts, report: &mut Report, opened: &std::io::Result<SourceRepo>) {
    let Some(head) = facts.head.clone() else {
        for p in [
            "source::SourceRepo::read",
            "source::SourceRepo::read_regular_file",
            "source::SourceRepo::versions",
        ] {
            report.exclude(p, repo, "*", "no HEAD commit to read a tree of");
        }
        return;
    };
    for commit in [head.as_str(), &repo.missing_oid()] {
        let which = if commit == head {
            "<head>"
        } else {
            "<missing>"
        };
        for path in [
            "a.md", "sub", "sub/to-b", "sub/deep", "nope", "mod", "a.md/x",
        ] {
            let ours = observe_answer(|| match opened {
                Ok(s) => rendered(s.read(commit, path, &BOUNDS), |found| match found {
                    Found::Files(files) => Outcome::Value(show_files(
                        &files
                            .into_iter()
                            .map(|f| (lossless(&f.path), f.mode.to_owned(), f.bytes))
                            .collect::<Vec<_>>(),
                    )),
                    Found::NoCommit => Outcome::Value("no commit".to_owned()),
                    Found::NoPath => Outcome::Absent,
                }),
                Err(e) => Outcome::Refused(format!("open: {e}")),
            });

            let label = format!("{which} {path}");
            report.recorded("source::SourceRepo::read", repo, &label, ours);
            let ours = observe_answer(|| match opened {
                Ok(s) => rendered(s.read_regular_file(commit, path, 1 << 20), |b| {
                    Outcome::opt(b.map(|b| format!("{:?}", lossless(&b))))
                }),
                Err(e) => Outcome::Refused(format!("open: {e}")),
            });

            report.recorded("source::SourceRepo::read_regular_file", repo, &label, ours);
        }
    }
    for (path, max) in [("a.md", 10), ("a.md", 1), ("sub", 10), ("nope", 10)] {
        let ours = observe_answer(|| match opened {
            Ok(s) => rendered(s.versions(path, max), |v| Outcome::Value(v.join("\n"))),
            Err(e) => Outcome::Refused(format!("open: {e}")),
        });
        report.recorded(
            "source::SourceRepo::versions",
            repo,
            &format!("{path} max {max}"),
            ours,
        );
    }
}

fn names(repo: &Repo, facts: &Facts, report: &mut Report, opened: &std::io::Result<SourceRepo>) {
    for name in [
        "refs/heads/main",
        "refs/tags/v1",
        "refs/tags/tree-tag",
        "refs/heads/nope",
        "refs/remotes/origin/HEAD",
        "refs/heads/feature/attached@review",
        "refs/worktree/private",
        "refs/heads/dangle",
        "HEAD",
    ] {
        let ours = observe_answer(|| match opened {
            Ok(s) => rendered(s.ref_commit(name), Outcome::opt),
            Err(e) => Outcome::Refused(format!("open: {e}")),
        });
        report.recorded("source::SourceRepo::ref_commit", repo, name, ours);

        let ours = observe_answer(|| match opened {
            Ok(s) => rendered(s.literal_ref(name), |r| Outcome::Value(format!("{r:?}"))),
            Err(e) => Outcome::Refused(format!("open: {e}")),
        });
        report.recorded("source::SourceRepo::literal_ref", repo, name, ours);
    }
    for name in [
        "refs/heads/main",
        "<head>",
        "<tag>",
        "<tree>",
        "<missing>",
        "refs/heads/nope",
        "refs/worktree/private",
        "HEAD",
        "main",
    ] {
        let full = fill(name, repo, facts);

        let ours = observe(|| match opened {
            Ok(s) => match s.commit_of_full(&full) {
                Ok(Some(found)) => Some(Outcome::opt(found)),
                Ok(None) => None,
                Err(e) => Some(Outcome::Refused(e.to_string())),
            },
            Err(e) => Some(Outcome::Refused(format!("open: {e}"))),
        });
        report.recorded("source::SourceRepo::commit_of_full", repo, name, ours);
    }
    let head = facts.head.clone().unwrap_or_default();
    for (label, prefix) in [
        ("<head:4>", head.get(..4).unwrap_or("0000").to_owned()),
        ("<head:8>", head.get(..8).unwrap_or("00000000").to_owned()),
        ("abc", "abc".to_owned()),
        ("<missing>", repo.missing_oid()),
    ] {
        let ours = observe(|| match opened {
            Ok(s) => match s.commits_with_prefix(&prefix) {
                Ok(Some(v)) => Some(Outcome::Value(v.join(" "))),
                Ok(None) => None,
                Err(e) => Some(Outcome::Refused(e.to_string())),
            },
            Err(e) => Some(Outcome::Refused(format!("open: {e}"))),
        });
        report.recorded("source::SourceRepo::commits_with_prefix", repo, label, ours);
    }
    for c in ["<head>", "<tag>", "<tree>", "<missing>", "abc"] {
        let full = fill(c, repo, facts);
        let ours = observe_answer(|| match opened {
            Ok(s) => rendered(s.has_commit(&full), |b| Outcome::Value(b.to_string())),
            Err(e) => Outcome::Refused(format!("open: {e}")),
        });

        report.recorded("source::SourceRepo::has_commit", repo, c, ours);
    }
    // The code main ref, as lib::code_main_ref names it from the
    // repository's own config and refs.

    let ours = observe_answer(|| match opened {
        Ok(s) => rendered(s.code_main_ref(), Outcome::Value),
        Err(e) => Outcome::Refused(format!("open: {e}")),
    });
    report.recorded(
        "source::SourceRepo::code_main_ref",
        repo,
        "code main ref",
        ours,
    );
}

fn history(repo: &Repo, facts: &Facts, report: &mut Report, opened: &std::io::Result<SourceRepo>) {
    let commits = [
        "<parent>",
        "<head>",
        "<side>",
        "<missing>",
        "refs/heads/side",
    ];
    let filled: Vec<String> = commits.iter().map(|c| fill(c, repo, facts)).collect();
    let names: Vec<&str> = filled.iter().map(String::as_str).collect();
    for tip in ["<head>", "HEAD", "<missing>"] {
        let tip_full = fill(tip, repo, facts);
        let ours = observe(|| match opened {
            Ok(s) => match s.in_history_of(&names, &tip_full) {
                Ok(Some(v)) => Some(Outcome::Value(format!("{v:?}"))),
                Ok(None) => None,
                Err(e) => Some(Outcome::Refused(e.to_string())),
            },
            Err(e) => Some(Outcome::Refused(format!("open: {e}"))),
        });

        // `None` for grafts or replace refs, or a tip naming no commit (or
        // that isn't a full id or a full ref).

        report.recorded(
            "source::SourceRepo::in_history_of",
            repo,
            &format!("{} in {tip}", commits.join(",")),
            ours,
        );
    }
    let ids = |s: &str| fill(s, repo, facts);
    for (base, head, main) in [
        ("<parent>", "<head>", None),
        ("<side>", "<head>", None),
        ("<parent>", "<head>", Some("<side>")),
        ("<side>", "<head>", Some("<parent>")),
    ] {
        let (b, h, m) = (ids(base), ids(head), main.map(ids));
        let label = format!("{base}..{head} main {main:?}");
        let missing = repo.missing_oid();
        if [&b, &h]
            .into_iter()
            .chain(m.as_ref())
            .any(|id| id == &missing)
        {
            report.exclude(
                "source::SourceRepo::own_commits",
                repo,
                &label,
                "an end names no commit here (own_commits takes full ids of commits it has)",
            );
            continue;
        }
        let ours = observe(|| match opened {
            Ok(s) => match s.own_commits(&b, &h, m.as_deref()) {
                Ok(Some(own)) => {
                    let mut credited = own.credited.clone();
                    credited.sort();
                    Some(Outcome::Value(format!(
                        "{}\ncredited {credited:?}",
                        show_messages(&own.commits)
                    )))
                }
                Ok(None) => None,
                Err(e) => Some(Outcome::Refused(e.to_string())),
            },
            Err(e) => Some(Outcome::Refused(format!("open: {e}"))),
        });
        report.recorded("source::SourceRepo::own_commits", repo, &label, ours);
    }
}

/// `drop_ref` and `pin` on a copy, `update-ref` on another; `ensure_bare`
/// beside `init --bare`.
pub fn run_writes(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        source_writes(repo, report);
        // A repository already there is kept as it is, as `init --bare`
        // keeps its refs and objects.
        let ours_copy = repo.copy("ours");

        let a = &ours_copy.repo;
        let ours =
            observe_answer(
                || match mdkg_git::source::ensure_bare(&a.common, repo.traits.sha256) {
                    Ok(()) => Outcome::Value(format!("kept\n{}", state(a))),
                    Err(e) => Outcome::Refused(e.to_string()),
                },
            );

        report.recorded("source::ensure_bare", repo, "already there", ours);
    }
    let Some(repo) = corpus.repos.first() else {
        return;
    };
    let scratch = repo.copy("bare");
    for (label, sha256) in [("new sha1", false), ("new sha256", true)] {
        let ours_dir = scratch.dir.join(format!("ours-{sha256}"));

        let ours = observe_answer(|| match mdkg_git::source::ensure_bare(&ours_dir, sha256) {
            Ok(()) => Outcome::Value(made_bare(&ours_dir)),
            Err(e) => Outcome::Refused(e.to_string()),
        });

        report.recorded("source::ensure_bare", repo, label, ours);
    }
    let file = scratch.dir.join("a-file");
    std::fs::write(&file, b"x").expect("a file");
    let ours = observe_answer(|| match mdkg_git::source::ensure_bare(&file, false) {
        Ok(()) => Outcome::Value(made_bare(&file)),
        Err(e) => Outcome::Refused(e.to_string()),
    });

    report.recorded("source::ensure_bare", repo, "a file there", ours);
}

/// What git reads of a new bare repository: bare, its object format, and
/// no refs.
fn made_bare(dir: &Path) -> String {
    let Ok(repo) = gix::open(dir) else {
        return "bare <refused> format <refused> refs \"<refused>\"".to_owned();
    };
    let bare = repo.is_bare();
    let hash = repo.object_hash();
    let refs = super::writes::refs(&repo);
    format!("bare {bare} format {hash} refs {refs:?}")
}

fn source_writes(repo: &Repo, report: &mut Report) {
    let facts = Facts::of(repo);
    for name in [
        "refs/heads/side",
        "refs/heads/loose",
        "refs/heads/nope",
        "refs/tags/v1",
    ] {
        let ours_copy = repo.copy("ours");

        let a = &ours_copy.repo;
        let ours = observe_answer(|| match SourceRepo::open(a.dir()) {
            Ok(s) => match s.drop_ref(name) {
                Ok(()) => Outcome::Value(format!("done\n{}", state(a))),
                Err(_) => Outcome::Value(format!("refused\n{}", state(a))),
            },
            Err(e) => Outcome::Refused(format!("open: {e}")),
        });

        report.recorded("source::SourceRepo::drop_ref", repo, name, ours);
    }
    for commit in ["<head>", "<tag>", "<missing>"] {
        let full = fill(commit, repo, &facts);
        let ours_copy = repo.copy("ours");

        let a = &ours_copy.repo;
        let ours = observe_answer(|| match SourceRepo::open(a.dir()) {
            Ok(s) => match s.pin(&full) {
                Ok(()) => Outcome::Value(format!("done\n{}", state(a))),
                Err(_) => Outcome::Value(format!("refused\n{}", state(a))),
            },
            Err(e) => Outcome::Refused(format!("open: {e}")),
        });

        report.recorded("source::SourceRepo::pin", repo, commit, ours);
    }
}
