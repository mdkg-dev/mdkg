//! The command shapes `plumbing::answer` and `history::read` answer, each
//! run against `git --git-dir <common>` itself: the same exit code and
//! standard output, or `None` (git runs it). A shape whose git exit isn't
//! 0 or 1 is git's to explain, so the primitive must leave it to git.

use super::corpus::{Corpus, Repo};
use super::inputs::Facts;
use super::probe::{Observed, Outcome, Report, lossless, observe};

pub const ANSWER_CLAIMS: &[&str] = &["plumbing::answer"];
pub const READ_CLAIMS: &[&str] = &["history::read"];

/// `history::read`'s shapes (`plumbing::answer` answers them too).
const READ_SHAPES: &[&[&str]] = &[
    &["rev-list", "--end-of-options", "<head>"],
    &["rev-list", "--end-of-options", "<parent>..<head>"],
    &[
        "rev-list",
        "--first-parent",
        "--parents",
        "--max-count=5",
        "--end-of-options",
        "<head>",
    ],
    &["rev-list", "--end-of-options", "refs/heads/main"],
    &["rev-list", "--end-of-options", "<missing>"],
    &[
        "rev-list",
        "--walk-reflogs",
        "--max-count=2",
        "--end-of-options",
        "refs/heads/main",
    ],
    &["merge-base", "--is-ancestor", "<parent>", "<head>"],
    &["merge-base", "--is-ancestor", "<head>", "<parent>"],
    &["merge-base", "--is-ancestor", "<missing>", "<head>"],
    &["merge-base", "<head>", "<side>"],
    &["merge-base", "--end-of-options", "<head>", "<side>"],
    &["merge-base", "--independent", "<head>", "<side>"],
    &["cat-file", "-t", "<head>"],
    &["cat-file", "-s", "<blob>"],
    &["cat-file", "blob", "<blob>"],
    &["cat-file", "-t", "<missing>"],
    &["rev-parse", "--verify", "--quiet", "refs/heads/main"],
    &["rev-parse", "--verify", "--quiet", "refs/heads/main^{tree}"],
    &["rev-parse", "--verify", "--quiet", "refs/heads/main^1"],
    &["rev-parse", "--verify", "--quiet", "refs/heads/nope"],
    &["rev-parse", "--verify", "--quiet", "<missing>"],
    &["show-ref", "--verify", "--quiet", "refs/heads/main"],
    &["show-ref", "--verify", "--quiet", "refs/heads/nope"],
    &["show-ref", "--verify", "--quiet", "refs/heads/broken"],
    &[
        "for-each-ref",
        "--format=%(refname)",
        "refs/heads/",
        "refs/tags/",
    ],
    &["for-each-ref", "--format=%(refname)", "refs/heads/"],
    &["ls-tree", "-z", "<tree>"],
    &[
        "--literal-pathspecs",
        "ls-tree",
        "-z",
        "--full-tree",
        "<head>",
        "--",
        "a.md",
    ],
    &[
        "--literal-pathspecs",
        "ls-tree",
        "-z",
        "--full-tree",
        "<head>",
        "--",
        "mod",
    ],
    &[
        "--literal-pathspecs",
        "ls-tree",
        "-z",
        "--full-tree",
        "<head>",
        "--",
        "new\nline.md",
    ],
    &[
        "diff",
        "--ignore-submodules=none",
        "--name-only",
        "--no-renames",
        "-z",
        "<parent>",
        "<head>",
    ],
    &[
        "diff-tree",
        "--ignore-submodules=none",
        "-r",
        "--no-commit-id",
        "--no-renames",
        "--name-only",
        "-z",
        "<parent>",
        "<head>",
    ],
    &[
        "diff-tree",
        "--ignore-submodules=none",
        "-r",
        "--no-commit-id",
        "--no-renames",
        "--name-only",
        "-z",
        "--root",
        "<head>",
    ],
    &[
        "log",
        "--no-show-signature",
        "--diff-merges=first-parent",
        "--ignore-submodules=none",
        "--no-renames",
        "--name-only",
        "-z",
        "--format=",
        "<parent>..<head>",
    ],
];

/// The shapes only `plumbing::answer` lists.
const ANSWER_SHAPES: &[&[&str]] = &[
    &["check-ref-format", "refs/heads/ok"],
    &["check-ref-format", "refs/heads/bad..name"],
    &["rev-parse", "--show-object-format"],
    &["symbolic-ref", "-q", "HEAD"],
    &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"],
    &["symbolic-ref", "-q", "refs/heads/alias"],
    &[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        "refs/heads/main",
    ],
    &[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        "refs/tags/v1^{commit}",
    ],
    &[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        "<head>:a.md",
    ],
    &[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        "<head>:mod",
    ],
    &[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        "<missing>",
    ],
    &["rev-parse", "<head>^{tree}"],
    &["ls-tree", "--full-tree", "-z", "<head>"],
    &[
        "ls-tree",
        "-r",
        "-z",
        "-l",
        "--full-tree",
        "--end-of-options",
        "<head>",
        "--",
        "sub",
        "a.md",
    ],
    &[
        "ls-tree",
        "-r",
        "-z",
        "--name-only",
        "<head>",
        "--",
        ":(literal)sub/",
    ],
    &["cat-file", "commit", "<head>"],
    &["cat-file", "-e", "<head>"],
    &["cat-file", "-e", "<missing>"],
    &[
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--name-only",
        "--no-commit-id",
        "<parent>",
        "<head>",
    ],
    &[
        "log",
        "-1",
        "--no-show-signature",
        "--format=%s",
        "<head>",
        "--",
    ],
    &[
        "log",
        "--no-show-signature",
        "--fixed-strings",
        "--grep=Task:",
        "--format=%H%x00%s%x00",
        "<head>",
        "--",
    ],
    &["rev-list", "--parents", "-n", "2", "<head>"],
    &[
        "for-each-ref",
        "--format=%(refname)%00%(objectname)",
        "refs/heads/",
    ],
];

/// The shape with `input` on standard input (no write: the corpus is
/// shared).
const INPUT_SHAPES: &[(&[&str], &[u8])] = &[
    (&["hash-object", "--stdin"], b"parity\n"),
    (&["hash-object", "--no-filters", "--stdin"], b"parity\r\n"),
];

fn args(shape: &[&str], repo: &Repo, facts: &Facts) -> Vec<String> {
    let missing = repo.missing_oid();
    let id = |o: &Option<String>| o.clone().unwrap_or_else(|| missing.clone());
    shape
        .iter()
        .map(|a| {
            a.replace("<head>", &id(&facts.head))
                .replace("<parent>", &id(&facts.parent))
                .replace("<side>", &id(&facts.side))
                .replace("<tree>", &id(&facts.tree))
                .replace("<blob>", &id(&facts.blob))
                .replace("<missing>", &missing)
        })
        .collect()
}

fn render(code: i32, stdout: &[u8]) -> Outcome {
    Outcome::Value(format!("exit {code}: {:?}", lossless(stdout)))
}

fn ours(f: impl FnOnce() -> std::io::Result<Option<mdkg_git::history::Output>>) -> Observed {
    observe(|| match f() {
        Ok(Some(out)) => Some(render(out.code, &out.stdout)),
        Ok(None) => None,
        Err(e) => Some(Outcome::Refused(e.to_string())),
    })
}

fn label(shape: &[&str]) -> String {
    shape.join(" ").escape_debug().to_string()
}

/// `answer` over its own shapes, or (`history_shapes`) over the ones it
/// shares with `history::read`: two tests, so they run side by side.
pub fn run_answer(corpus: &Corpus, report: &mut Report, history_shapes: bool) {
    let shapes = if history_shapes {
        READ_SHAPES
    } else {
        ANSWER_SHAPES
    };
    for repo in &corpus.repos {
        let facts = Facts::of(repo);
        for shape in shapes {
            let args = args(shape, repo, &facts);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let ours = ours(|| mdkg_git::plumbing::answer(&repo.common, &args, None));

            report.recorded("plumbing::answer", repo, &label(shape), ours);
        }
        for (shape, input) in INPUT_SHAPES.iter().filter(|_| !history_shapes) {
            let ours = ours(|| mdkg_git::plumbing::answer(&repo.common, shape, Some(input)));

            report.recorded("plumbing::answer", repo, &label(shape), ours);
        }
    }
}

pub fn run_read(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        let facts = Facts::of(repo);
        for shape in READ_SHAPES {
            let args = args(shape, repo, &facts);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let ours = ours(|| mdkg_git::history::read(&repo.common, &args));

            report.recorded("history::read", repo, &label(shape), ours);
        }
    }
}
