//! `ObjectReader` against the `git cat-file --batch-command` it replaces
//! (`info` as `--batch-check`, `contents` as `--batch`), and its trees
//! against `git ls-tree`.

use super::corpus::{Corpus, Repo};
use super::inputs::Facts;
use super::probe::{Outcome, Report, lossless, observe_answer};

pub const CLAIMS: &[&str] = &[
    "lib::ObjectReader::info",
    "lib::ObjectReader::contents",
    "lib::ObjectReader::tree",
];

const CAP: u64 = 1 << 20;

/// Names, `<head>` and `<missing>` standing for those ids.
const NAMES: &[&str] = &[
    "HEAD",
    "HEAD^{tree}",
    "HEAD:a.md",
    "HEAD:sub",
    "HEAD:mod",
    "HEAD:selfmod",
    "HEAD:gone.md",
    "HEAD:sp ace.md",
    "HEAD:new\nline.md",
    "refs/heads/ghost",
    "refs/tags/v1",
    "<head>",
    "<missing>",
    "",
];

fn named(name: &str, repo: &Repo, facts: &Facts) -> String {
    name.replace("<head>", &facts.head_or_missing(repo))
        .replace("<missing>", &repo.missing_oid())
}

pub(super) fn batch_requests(repo: &Repo) -> impl Iterator<Item = String> + '_ {
    let facts = Facts::of(repo);
    NAMES
        .iter()
        .map(move |name| named(name, repo, &facts))
        .filter(|name| !name.is_empty() && !name.contains(['\n', '\0']))
        .flat_map(|name| [format!("info {name}\n"), format!("contents {name}\n")])
}

pub fn run(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        mdkg_git::checked_worktree(repo.dir()).ok();
        let facts = Facts::of(repo);

        for label in NAMES {
            let name = named(label, repo, &facts);
            let label = label.escape_debug().to_string();
            // A reader per probe: the git backend starts at `open`.
            let ours = observe_answer(|| {
                Outcome::from_result(
                    mdkg_git::ObjectReader::open(repo.dir()).and_then(|mut r| r.info(&name)),
                    |info| Outcome::opt(info.map(|i| format!("{} {} {}", i.oid, i.kind, i.size))),
                )
            });

            report.recorded("lib::ObjectReader::info", repo, &label, ours);
            let ours =
                observe_answer(|| {
                    Outcome::from_result(
                        mdkg_git::ObjectReader::open(repo.dir())
                            .and_then(|mut r| r.contents(&name, CAP)),
                        |found| {
                            Outcome::opt(found.map(|(i, data)| {
                                format!("{} {} {} {data:?}", i.oid, i.kind, i.size)
                            }))
                        },
                    )
                });

            report.recorded("lib::ObjectReader::contents", repo, &label, ours);
            let ours = observe_answer(|| {
                Outcome::from_result(
                    mdkg_git::ObjectReader::open(repo.dir()).and_then(|mut r| r.tree(&name, CAP)),
                    |found| {
                        Outcome::opt(found.map(|(i, entries)| {
                            let entries: Vec<String> = entries
                                .iter()
                                .map(|e| format!("{} {:?} {}", e.mode, lossless(&e.name), e.oid))
                                .collect();
                            format!("{}\n{}", i.oid, entries.join("\n"))
                        }))
                    },
                )
            });
            report.recorded("lib::ObjectReader::tree", repo, &label, ours);
        }
    }
}
