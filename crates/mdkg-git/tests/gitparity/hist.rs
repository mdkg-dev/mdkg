//! mdkg-git's history reads against the git commands their docs name:
//! `merge-base --is-ancestor`, `rev-parse --verify <name>^{commit}`,
//! `show-ref`, `rev-parse --disambiguate`, `ls-tree -r -l` and `rev-list
//! --left-right --count`.

use super::corpus::{Corpus, Repo};
use super::inputs::{Facts, hex_bytes};
use super::probe::{Outcome, Report, lossless, observe, observe_answer};

pub const CLAIMS: &[&str] = &[
    "history::in_history_of",
    "history::commit_of_full",
    "history::ref_commit",
    "history::is_ancestor_of",
    "history::is_ancestor_in_common",
    "plumbing::commit_head",
    "plumbing::prepared_commit_ident",
];

fn fill(s: &str, repo: &Repo, facts: &Facts) -> String {
    let missing = repo.missing_oid();
    let id = |o: &Option<String>| o.clone().unwrap_or_else(|| missing.clone());
    s.replace("<head>", &id(&facts.head))
        .replace("<parent>", &id(&facts.parent))
        .replace("<side>", &id(&facts.side))
        .replace("<tag>", &id(&facts.tag))
        .replace("<missing>", &missing)
}

pub(super) const FULL_NAMES: &[&str] = &[
    "refs/heads/main",
    "<head>",
    "<tag>",
    "refs/tags/v1",
    "refs/tags/tree-tag",
    "refs/heads/nope",
    "refs/heads/broken",
    "refs/heads/ghost",
    "refs/heads/dangle",
    "refs/heads/alias",
    "refs/remotes/origin/HEAD",
    "refs/heads/feature/attached@review",
    "refs/worktree/private",
    "refs/bisect/bad",
    "HEAD",
    "main",
    "<missing>",
];

pub const TREE_CLAIMS: &[&str] = &[
    "history::commits_with_prefix",
    "history::blobs_under",
    "history::lag",
];

/// `is_ancestor_in_common` against `git --git-dir <common> merge-base
/// --is-ancestor`, and `is_ancestor_of` against the same in the worktree
/// (where `HEAD` and short names are resolved first).
fn ancestry(repo: &Repo, report: &mut Report, facts: &Facts) {
    let pairs = [
        ("<parent>", "<head>"),
        ("<head>", "<parent>"),
        ("<head>", "<head>"),
        ("<side>", "<head>"),
        ("<missing>", "<head>"),
        ("<head>", "<missing>"),
        ("<tag>", "<head>"),
        ("refs/tags/v1", "refs/heads/main"),
        ("refs/heads/side", "refs/heads/main"),
    ];
    for (a, h) in pairs {
        let (af, hf) = (fill(a, repo, facts), fill(h, repo, facts));
        let label = format!("{a} in {h}");
        let ours = observe(|| {
            Some(Outcome::from_result(
                mdkg_git::history::is_ancestor_in_common(&repo.common, &af, &hf),
                |b| Outcome::Value(b.to_string()),
            ))
        });

        // Layouts its in-process reader defers go to the hardened runner.

        report.recorded("history::is_ancestor_in_common", repo, &label, ours);
    }
    let worktree_pairs = [
        ("HEAD~1", "HEAD"),
        ("HEAD", "HEAD~1"),
        ("side", "main"),
        ("main", "HEAD"),
        ("v1", "HEAD"),
        ("nope", "HEAD"),
        ("<missing>", "HEAD"),
    ];
    for (a, h) in worktree_pairs {
        let (af, hf) = (fill(a, repo, facts), fill(h, repo, facts));
        let label = format!("{a} in {h}");
        let ours = observe(|| {
            Some(Outcome::from_result(
                mdkg_git::history::is_ancestor_of(repo.dir(), &af, &hf),
                |b| Outcome::Value(b.to_string()),
            ))
        });

        report.recorded("history::is_ancestor_of", repo, &label, ours);
    }
}

/// `commit_head` against `rev-list --parents -n 1` and `log -1
/// --format=%s`, for a name `cat-file -t` calls a commit (none otherwise).
fn commit_head(repo: &Repo, report: &mut Report, facts: &Facts) {
    for name in [
        "<head>",
        "<parent>",
        "<side>",
        "<tag>",
        "<missing>",
        "refs/heads/main",
        "HEAD",
    ] {
        let full = fill(name, repo, facts);
        let ours = observe_answer(|| {
            Outcome::from_result(mdkg_git::plumbing::commit_head(repo.dir(), &full), |h| {
                h.map_or(Outcome::Absent, |h| {
                    Outcome::Value(format!(
                        "{}\n{}",
                        h.parents.join(" "),
                        lossless(h.subject.as_bytes())
                    ))
                })
            })
        });
        // The name as rev-parse --verify reads it (exit 1: none; a
        // repository git won't open refuses), then that object's type.

        report.recorded("plumbing::commit_head", repo, name, ours);
    }
}

/// `prepared_commit_ident` of a commit object's bytes against `log -1
/// --date=format:%z --format=%cn%x00%ce%x00%cd%x00%ct`: the committer's
/// name, email, zone in minutes east, and timestamp.
fn prepared_ident(repo: &Repo, report: &mut Report) {
    for name in ["<head>", "<parent>", "<side>"] {
        let Some(raw) = super::fixtures::input(repo.name, &format!("prepared {name}")) else {
            report.exclude(
                "plumbing::prepared_commit_ident",
                repo,
                name,
                "git reads no such commit to give it",
            );
            continue;
        };
        let bytes = hex_bytes(raw);
        let ours = observe_answer(|| {
            Outcome::from_result(
                mdkg_git::plumbing::prepared_commit_ident(&bytes, repo.hex_len()),
                |i| {
                    Outcome::Value(format!(
                        "{}\n{}\n{}\n{}",
                        lossless(i.name.as_bytes()),
                        lossless(i.email.as_bytes()),
                        i.offset_minutes,
                        i.reflog_seconds
                            .map_or_else(String::new, |seconds| seconds.to_string())
                    ))
                },
            )
        });

        report.recorded("plumbing::prepared_commit_ident", repo, name, ours);
    }
}

pub fn run(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        let facts = Facts::of(repo);

        ancestry(repo, report, &facts);
        commit_head(repo, report, &facts);
        prepared_ident(repo, report);
        // in_history_of: each commit against the tip, as merge-base
        // --is-ancestor answers (a name git can't read is "not in it");
        // `None` when the tip names no commit.
        let commits = [
            "<parent>",
            "<head>",
            "<side>",
            "<missing>",
            "refs/tags/v1",
            "refs/heads/side",
        ];
        for tip in ["<head>", "refs/heads/main", "<missing>"] {
            let tip_full = fill(tip, repo, &facts);
            let filled: Vec<String> = commits.iter().map(|c| fill(c, repo, &facts)).collect();
            let names: Vec<&str> = filled.iter().map(String::as_str).collect();
            let ours = observe(|| {
                match mdkg_git::history::in_history_of(&repo.common, &names, &tip_full) {
                    Ok(Some(v)) => Some(Outcome::Value(format!("{v:?}"))),
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                }
            });

            // `None` when the tip names no commit.

            report.recorded(
                "history::in_history_of",
                repo,
                &format!("{} in {tip}", commits.join(",")),
                ours,
            );
        }
        for label in FULL_NAMES {
            let name = fill(label, repo, &facts);
            let ours = observe(
                || match mdkg_git::history::commit_of_full(&repo.common, &name) {
                    Ok(Some(found)) => Some(Outcome::opt(found)),
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                },
            );
            // `None` for a name that is neither a full id nor a full ref.

            report.recorded("history::commit_of_full", repo, label, ours);
            if !name.starts_with("refs/") {
                continue;
            }
            let ours = observe(
                || match mdkg_git::history::ref_commit(&repo.common, &name) {
                    Ok(Some(found)) => Some(Outcome::Value(format!("{found:?}"))),
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                },
            );
            report.recorded("history::ref_commit", repo, label, ours);
        }
    }
}

pub fn run_trees(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        let facts = Facts::of(repo);

        let head = facts.head.clone().unwrap_or_default();
        let tag = facts.tag.clone().unwrap_or_default();
        let mut prefixes: Vec<(String, String)> = vec![
            ("0000".to_owned(), "0000".to_owned()),
            ("abc".to_owned(), "abc".to_owned()),
            ("<missing>".to_owned(), repo.missing_oid()),
        ];
        if head.len() >= 8 {
            prefixes.push(("<head:4>".to_owned(), head[..4].to_owned()));
            prefixes.push(("<head:8>".to_owned(), head[..8].to_owned()));
            prefixes.push(("<head>".to_owned(), head.clone()));
            prefixes.push(("<head>0".to_owned(), format!("{head}0")));
        }
        if tag.len() >= 8 {
            prefixes.push(("<tag:8>".to_owned(), tag[..8].to_owned()));
        }
        for (label, prefix) in &prefixes {
            let ours =
                observe(
                    || match mdkg_git::history::commits_with_prefix(&repo.common, prefix) {
                        Ok(Some(v)) => Some(Outcome::Value(v.join(" "))),
                        Ok(None) => None,
                        Err(e) => Some(Outcome::Refused(e.to_string())),
                    },
                );
            report.recorded("history::commits_with_prefix", repo, label, ours);
        }
        for rev in ["refs/heads/main", "<head>"] {
            let rev_full = fill(rev, repo, &facts);
            for prefix in [
                "sub",
                "a.md",
                "nope",
                "dir",
                "mod",
                "new\nline.md",
                "sub/deep",
            ] {
                let ours = observe(|| {
                    match mdkg_git::history::blobs_under(repo.dir(), &rev_full, prefix) {
                        Ok(Some(v)) => Some(Outcome::Value(
                            v.iter()
                                .map(|b| format!("{:?} {} {}", lossless(&b.path), b.oid, b.size))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )),
                        Ok(None) => None,
                        Err(e) => Some(Outcome::Refused(e.to_string())),
                    }
                });

                report.recorded(
                    "history::blobs_under",
                    repo,
                    &format!("{rev} {}", prefix.escape_debug()),
                    ours,
                );
            }
        }
        for main in [
            "refs/heads/main",
            "main",
            "side",
            "refs/heads/side",
            "refs/remotes/origin/main",
            "nope",
        ] {
            let ours = observe(|| match mdkg_git::history::lag(&repo.git_dir, main) {
                Some(Some((full, ahead, behind))) => {
                    Some(Outcome::Value(format!("{full} {ahead} {behind}")))
                }
                Some(None) => Some(Outcome::Absent),
                None => None,
            });
            report.recorded("history::lag", repo, main, ours);
        }
    }
}

pub const RANGE_CLAIMS: &[&str] = &["history::range_messages", "history::ref_advance"];
pub const MERGE_CLAIMS: &[&str] = &["history::clean_remerge", "hand_edits::path_history"];

/// Commit ids and their messages, one per line.
pub fn show_messages(v: &[(String, Vec<u8>)]) -> String {
    v.iter()
        .map(|(id, m)| format!("{id} {:?}", lossless(m)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The ends a range read names: full ids, full refs and `HEAD`.
const RANGES: &[(&str, &str)] = &[
    ("<parent>", "<head>"),
    ("<head>", "<head>"),
    ("<head>", "<parent>"),
    ("refs/heads/side", "refs/heads/main"),
    ("refs/heads/main", "HEAD"),
    ("<parent>", "refs/tags/v1"),
    ("refs/heads/l", "refs/heads/clean"),
    ("refs/heads/main", "refs/heads/criss"),
    ("<missing>", "<head>"),
    ("<parent>", "refs/heads/nope"),
    ("<parent>", "refs/tags/tree-tag"),
];

/// The merges a remerge check reads ([`super::corpus`]'s `merges`), and
/// names that aren't merges.
const MERGES: &[&str] = &[
    "refs/heads/clean",
    "refs/heads/hand",
    "refs/heads/ours",
    "refs/heads/conflict",
    "refs/heads/criss",
    "refs/heads/main",
    "<missing>",
];

const MERGE_PATHS: &[&[&str]] = &[
    &["a.md"],
    &["c.md"],
    &["b.md"],
    &["a.md", "c.md"],
    &["nope"],
];

pub fn run_ranges(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        let facts = Facts::of(repo);

        for (base, head) in RANGES {
            let (b, h) = (fill(base, repo, &facts), fill(head, repo, &facts));
            let ours = observe(
                || match mdkg_git::history::range_messages(&repo.common, &b, &h) {
                    Ok(Some(v)) => Some(Outcome::Value(show_messages(&v))),
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                },
            );
            // Either end naming no commit leaves it to git.

            report.recorded(
                "history::range_messages",
                repo,
                &format!("{base}..{head}"),
                ours,
            );
        }
        for (name, from, whole) in [
            ("refs/heads/main", Some("<parent>"), false),
            ("refs/heads/main", Some("<head>"), true),
            ("refs/heads/main", None, true),
            ("refs/heads/main", None, false),
            ("refs/heads/main", Some("<side>"), true),
            ("refs/heads/main", Some("<side>"), false),
            ("refs/heads/main", Some("<missing>"), true),
            ("refs/tags/v1", Some("<parent>"), false),
            ("refs/tags/tree-tag", None, true),
            ("refs/heads/nope", None, true),
            ("refs/heads/clean", Some("refs/heads/l"), false),
        ] {
            let from_full = from.map(|f| fill(f, repo, &facts));
            let ours = observe(|| {
                match mdkg_git::history::ref_advance(
                    &repo.common,
                    name,
                    from_full.as_deref(),
                    whole,
                ) {
                    Ok(Some(a)) => Some(Outcome::Value(format!(
                        "tip {:?} rewritten {}\n{}",
                        a.tip,
                        a.rewritten,
                        show_messages(&a.commits)
                    ))),
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                }
            });

            report.recorded(
                "history::ref_advance",
                repo,
                &format!("{name} from {from:?} whole {whole}"),
                ours,
            );
        }
    }
}

pub fn run_merges(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        let facts = Facts::of(repo);

        for merge in MERGES {
            let merge_full = fill(merge, repo, &facts);

            // `None`: names no commit; else whether it has two parents.

            for paths in MERGE_PATHS {
                let owned: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
                let ours = observe(|| {
                    match mdkg_git::history::clean_remerge(&repo.common, &merge_full, &owned) {
                        Ok(Some(clean)) => Some(Outcome::Value(clean.to_string())),
                        Ok(None) => None,
                        Err(e) => Some(Outcome::Refused(e.to_string())),
                    }
                });

                report.recorded(
                    "history::clean_remerge",
                    repo,
                    &format!("{merge} {}", paths.join(",")),
                    ours,
                );
            }
        }
        for (base, head, paths, limit) in [
            ("<parent>", "<head>", &["a.md"][..], 10),
            ("<parent>", "<head>", &["b.md", "nope"][..], 10),
            (
                "refs/heads/side",
                "refs/heads/main",
                &["a.md", "sub"][..],
                10,
            ),
            ("refs/heads/side", "refs/heads/main", &["a.md"][..], 1),
            ("refs/heads/l", "refs/heads/clean", &["a.md"][..], 10),
            ("refs/heads/l", "refs/heads/ours", &["a.md"][..], 10),
            ("refs/heads/l", "refs/heads/ours", &["c.md"][..], 10),
            (
                "refs/heads/main",
                "refs/heads/criss",
                &["d.md", "c.md"][..],
                10,
            ),
            ("<missing>", "<head>", &["a.md"][..], 10),
        ] {
            let (b, h) = (fill(base, repo, &facts), fill(head, repo, &facts));
            let owned: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
            let ours = observe(|| {
                match mdkg_git::hand_edits::path_history(&repo.common, &b, &h, &owned, limit) {
                    Ok(Some(v)) => Some(Outcome::Value(v.join("\n"))),
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                }
            });

            report.recorded(
                "hand_edits::path_history",
                repo,
                &format!("{base}..{head} {} max {limit}", paths.join(",")),
                ours,
            );
        }
    }
}
