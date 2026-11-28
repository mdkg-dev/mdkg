//! Config reads against `git config --file <file>` (includes off, as
//! `--file` has them), the main-ref and lease-scope settings against the
//! same, `require_files_ref_storage` against `rev-parse
//! --show-ref-format`, and `blob_id` against `hash-object`.

use super::corpus::{Corpus, Repo};
use super::inputs::Facts;
use super::probe::{Outcome, Report, lossless, observe_answer};

pub const CLAIMS: &[&str] = &[
    "lib::own_config_value",
    "lib::own_config_values",
    "lib::own_config_keys",
    "lib::worktree_config_value",
    "lib::parse_config_snapshot",
    "lib::require_files_ref_storage",
    "lib::main_ref",
    "lib::main_ref_named",
    "lib::configured_main_ref",
    "lib::code_main_ref",
    "lib::lease_scope",
    "lib::blob_id",
    "config::own_entries",
    "tracking::branch_tracked_in_process",
];

const KEYS: &[&str] = &[
    "core.bare",
    "core.logallrefupdates",
    "core.logAllRefUpdates",
    "core.repositoryformatversion",
    "extensions.worktreeconfig",
    "include.path",
    "parity.key",
    "parity.bytes",
    "parity.list",
    "mdkg.mainref",
    "nope.key",
    "user.name",
];

pub fn run(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        for key in KEYS {
            let ours = observe_answer(|| {
                Outcome::from_result(mdkg_git::own_config_value(&repo.common, key), Outcome::opt)
            });

            report.recorded("lib::own_config_value", repo, key, ours);
            let ours = observe_answer(|| {
                Outcome::from_result(mdkg_git::own_config_values(&repo.common, key), |v| {
                    Outcome::Value(v.join("\n"))
                })
            });

            report.recorded("lib::own_config_values", repo, key, ours);
            let ours = observe_answer(|| {
                Outcome::from_result(
                    mdkg_git::worktree_config_value(&repo.git_dir, key),
                    Outcome::opt,
                )
            });

            report.recorded("lib::worktree_config_value", repo, key, ours);
        }
        let ours = observe_answer(|| {
            Outcome::from_result(mdkg_git::own_config_keys(&repo.common), |v| {
                Outcome::Value(lossless(v.join("\n").as_bytes()))
            })
        });

        report.recorded("lib::own_config_keys", repo, "keys", ours);
        own_entries(repo, report);
        if let Ok(bytes) = std::fs::read(repo.common.join("config")) {
            snapshot(repo, report, "the repository config", &bytes);
        }
        let ours = observe_answer(|| {
            Outcome::from_result(mdkg_git::require_files_ref_storage(&repo.common), |()| {
                Outcome::Value("files".to_owned())
            })
        });

        report.recorded("lib::require_files_ref_storage", repo, "ref storage", ours);
        main_ref(repo, report);
        // After main_ref: its own-config reads warm the cache main_ref's
        // declared fallbacks would read from.
        tracking(corpus, repo, report);
        if repo.name == "plain" {
            tracking_review_cases(repo, report);
        }
        if matches!(repo.name, "big-config" | "nonutf8-config") {
            tracking_worktree(repo, report);
        }
    }
    // Snapshots of hand-written configs, each as git lists it.
    if let Some(repo) = corpus.repos.iter().find(|r| r.name == "plain") {
        for (label, bytes) in SNAPSHOTS {
            snapshot(repo, report, label, bytes);
        }
        for (label, data) in BLOBS {
            blob(corpus, report, label, data);
        }
    }
}

const SNAPSHOTS: &[(&str, &[u8])] = &[
    ("implicit true", b"[a]\n\tflag\n"),
    ("key before a section", b"key = v\n[a]\n\tb = c\n"),
    ("quoted subsection", b"[x \"Sub\"]\n\tK = \"q\\\"uoted\"\n"),
    ("dotted subsection", b"[x.Sub]\n\tk = v\n"),
    ("continued value", b"[a]\n\tb = one \\\n two\n"),
    (
        "comment in a value",
        b"[a]\n\tb = v ; comment\n\tc = \"v ; kept\"\n",
    ),
    ("unterminated section", b"[bad\n"),
    ("not UTF-8", b"[a]\n\tb = caf\xe9\n"),
    ("empty", b""),
];

const BLOBS: &[(&str, &[u8])] = &[
    ("empty", b""),
    ("a line", b"parity\n"),
    ("CRLF", b"one\r\ntwo\r\n"),
    ("NUL bytes", b"\0\0\0binary\0"),
];

/// Captured config files for `branch_tracked_in_process`, by label: each
/// file's text, `{n}` naming the case's folder (an include's target).
/// One captured file: its name in the case's folder and its text.
type Captured = (&'static str, &'static [u8]);

const CAPTURED: &[(&str, &[Captured])] = &[
    ("none", &[]),
    (
        "side tracked",
        &[("global", b"[branch \"side\"]\n\tremote = origin\n")],
    ),
    (
        "main merge through an include",
        &[
            ("global", b"[include]\n\tpath = more\n"),
            ("more", b"[branch \"main\"]\n\tmerge = refs/heads/main\n"),
        ],
    ),
    (
        "main through a conditional include",
        &[(
            "global",
            b"[includeIf \"onbranch:main\"]\n\tpath = more\n[x]\n\ty = 1\n",
        )],
    ),
    ("a missing file", &[("absent", b"")]),
    (
        "a key in another case",
        &[("global", b"[BRANCH \"main\"]\n\tREMOTE = origin\n")],
    ),
];

/// `branch_tracked_in_process` against git: whether `git config --file
/// <f> --includes --get-regexp ^branch\.<b>\.(remote|merge)$` finds a key
/// in any captured file, or `git config --local` (and `--worktree` under
/// extensions.worktreeConfig) in the checkout's own. It never starts git.
fn tracking(corpus: &Corpus, repo: &Repo, report: &mut Report) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for (label, files) in CAPTURED {
        let dir = corpus.root.join("scratch").join(format!(
            "{}-tracking-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let mut captured = Vec::new();
        for (name, text) in *files {
            let path = dir.join(name);
            if *name != "absent" {
                std::fs::write(&path, text).expect("a captured config");
            }
            // An include's target is reached through the file naming it.
            if *name != "more" {
                captured.push(path);
            }
        }
        for branch in ["main", "side", "nope"] {
            tracking_probe(repo, report, label, branch, &captured);
        }
    }
    mdkg_git::fresh_reads();
}

/// Git 2.50.1 captured these results from each corpus checkout with the
/// extensions below, using `git config --includes --get-regexp` in isolation.
fn tracking_worktree(repo: &Repo, report: &mut Report) {
    use std::io::Write as _;

    for (label, value) in [("enabled", "true"), ("empty", "\"\"")] {
        let copy = repo.copy("tracking-worktree");
        let mut common = std::fs::OpenOptions::new()
            .append(true)
            .open(copy.repo.common.join("config"))
            .expect("open copied common config");
        writeln!(common, "\n[extensions]\n\tworktreeConfig = {value}").expect("set extension");
        std::fs::write(
            copy.repo.git_dir.join("config.worktree"),
            b"[branch \"side\"]\n\tremote = origin\n",
        )
        .expect("write per-worktree tracking config");
        tracking_probe(
            &copy.repo,
            report,
            &format!("worktree config {label}"),
            "side",
            &[],
        );
    }
    mdkg_git::fresh_reads();
}

fn tracking_probe(
    repo: &Repo,
    report: &mut Report,
    label: &str,
    branch: &str,
    captured: &[std::path::PathBuf],
) {
    mdkg_git::fresh_reads();
    let before = crate::config::parses();
    let ours = observe_answer(|| {
        Outcome::from_result(
            mdkg_git::branch_tracked_in_process(repo.dir(), branch, captured),
            |tracked| Outcome::Value(tracked.to_string()),
        )
    });
    if repo.name == "plain" && label == "none" && branch == "main" {
        assert_eq!(crate::config::parses() - before, 1, "one common snapshot");
    }
    report.recorded(
        "tracking::branch_tracked_in_process",
        repo,
        &format!("{label}: {branch}"),
        ours,
    );
}

fn tracking_review_cases(repo: &Repo, report: &mut Report) {
    use std::io::Write as _;

    let branch = "[branch \"side\"]\n\tremote = origin\n";
    let include = "[includeIf \"onbranch:no-such-branch\"]\n\tpath = ";
    let copy = repo.copy("tracking-conditional");
    let captured = copy.repo.dir().join("captured");
    std::fs::create_dir(copy.repo.dir().join("target")).expect("conditional include target");
    std::fs::write(&captured, format!("{branch}{include}target\n")).expect("captured config");
    tracking_probe(
        &copy.repo,
        report,
        "tracking before conditional include",
        "side",
        &[captured],
    );
    let mut common = std::fs::OpenOptions::new()
        .append(true)
        .open(copy.repo.common.join("config"))
        .expect("copied common config");
    writeln!(common, "{branch}{include}../target").expect("common config with conditional include");
    tracking_probe(
        &copy.repo,
        report,
        "a conditional include in common config",
        "side",
        &[],
    );

    let copy = repo.copy("tracking-symlink");
    let mut common = std::fs::OpenOptions::new()
        .append(true)
        .open(copy.repo.common.join("config"))
        .expect("copied common config");
    write!(common, "{branch}").expect("local tracking key");
    let admin = copy.repo.dir().join("admin");
    std::fs::rename(&copy.repo.git_dir, &admin).expect("move Git admin directory");
    std::os::unix::fs::symlink(&admin, &copy.repo.git_dir)
        .expect("link .git to its admin directory");
    tracking_probe(&copy.repo, report, "a symlinked .git", "side", &[]);
    mdkg_git::fresh_reads();
    let trust = mdkg_git::WorktreeTrust {
        common: Some(admin),
        worktree: None,
    };
    mdkg_git::with_worktree_trust(&trust, || {
        let before = crate::config::parses();
        assert!(mdkg_git::branch_tracked_in_process(copy.repo.dir(), "side", &[]).is_err());
        assert_eq!(crate::config::parses(), before, "pin checked before config");
    });
}

/// `own_entries` against `git config --file <common>/config --no-includes
/// --null --list`, each entry as git prints it: the key, then a newline
/// and the value when it has one, then a NUL.
fn own_entries(repo: &Repo, report: &mut Report) {
    let ours = observe_answer(|| {
        Outcome::from_result(mdkg_git::config::own_entries(&repo.common), |v| {
            let mut out = Vec::new();
            for (key, value) in v {
                out.extend_from_slice(key.as_bytes());
                if let Some(value) = value {
                    out.push(b'\n');
                    out.extend_from_slice(&value);
                }
                out.push(0);
            }
            Outcome::Value(out.escape_ascii().to_string())
        })
    });
    // Raw bytes on both sides: a byte a lossy decoding replaces differs.

    report.recorded("config::own_entries", repo, "entries", ours);
}

fn snapshot(repo: &Repo, report: &mut Report, label: &str, bytes: &[u8]) {
    let ours = observe_answer(|| {
        Outcome::from_result(mdkg_git::parse_config_snapshot(repo.dir(), bytes), |v| {
            Outcome::Value(format!("{:?}", lossless(&v)))
        })
    });

    report.recorded("lib::parse_config_snapshot", repo, label, ours);
}

fn blob(corpus: &Corpus, report: &mut Report, label: &str, data: &[u8]) {
    for repo in &corpus.repos {
        let like = Facts::of(repo).head_or_missing(repo);
        let ours = observe_answer(|| Outcome::opt(mdkg_git::blob_id(data, &like)));

        report.recorded("lib::blob_id", repo, label, ours);
    }
}

/// `mdkg.mainRef` and `mdkg.leaseScope` from the repository's own config,
/// as `git config --file` reads them (no `$MDKG_MAIN_REF` here: the
/// environment is scrubbed).
fn main_ref(repo: &Repo, report: &mut Report) {
    // A config its in-process reader refuses (over 1 MiB, a value that
    // isn't UTF-8) is read by git.
    // A config its in-process reader refuses (over 1 MiB) is read by git;
    // `main_ref` reads a value that isn't UTF-8 through git too.

    // Which refs exist is git's to say in a reftable.

    let dir = repo.dir();
    let ours = observe_answer(|| Outcome::Value(mdkg_git::main_ref(dir)));
    report.recorded("lib::main_ref", repo, "main ref", ours);
    let ours = observe_answer(|| Outcome::Value(mdkg_git::main_ref_named(dir, None)));
    report.recorded("lib::main_ref_named", repo, "main ref", ours);
    let ours = observe_answer(|| Outcome::Value(mdkg_git::configured_main_ref(dir)));
    report.recorded("lib::configured_main_ref", repo, "main ref", ours);

    let ours =
        observe_answer(|| Outcome::from_result(mdkg_git::code_main_ref(dir), Outcome::Value));
    report.recorded("lib::code_main_ref", repo, "code main ref", ours);

    let ours = observe_answer(|| Outcome::opt(mdkg_git::lease_scope(dir)));
    report.recorded("lib::lease_scope", repo, "lease scope", ours);
}
