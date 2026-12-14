//! Writes, each made on one copy of a corpus repository by mdkg-git and on
//! another by git (`update-ref --no-deref`, `commit-tree`), then compared:
//! whether it was made, every ref, and every ref log's entries (old id, new
//! id and message; who and when aside). A primitive that answers "git
//! must" leaves the write to git, which is git's answer by construction.

use std::fs;
use std::io::Write as _;
use std::ops::RangeInclusive;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use mdkg_git::commit::{Named, Op, Request, Stopped, commit_at};

use super::corpus::{Corpus, Repo};
use super::inputs::Facts;
use super::probe::{Observed, Outcome, Report, lossless, observe, observe_answer};
use super::scrub::Home;

pub const UPDATE_CLAIMS: &[&str] = &["plumbing::update_ref"];
pub const COMMIT_CLAIMS: &[&str] = &[
    "plumbing::commit_tree",
    "plumbing::ident::Stamp::now",
    "plumbing::ident::configured",
];
pub const REBUILD_CLAIMS: &[&str] = &["plumbing::rebuild_prepared_commit"];
pub const NAMED_CLAIMS: &[&str] = &["commit::commit_at"];

fn ident() -> mdkg_git::plumbing::Ident {
    mdkg_git::plumbing::Ident {
        name: "Parity".to_owned(),
        email: "parity@example.invalid".to_owned(),
        offset_minutes: 0,
        reflog_seconds: None,
    }
}

struct Case {
    label: &'static str,
    name: &'static str,
    /// `None` deletes.
    new: Option<&'static str>,
    old: &'static str,
    /// The repositories it runs in; empty for every writable one.
    only: &'static [&'static str],
}

const CASES: &[Case] = &[
    Case {
        label: "create refs/heads/a over packed refs/heads/a/b",
        name: "refs/heads/a",
        new: Some("<head>"),
        old: "<zero>",
        only: &["packed-df"],
        // A packed D/F neighbour is git's to refuse.
    },
    Case {
        label: "create refs/heads/c/d under packed refs/heads/c",
        name: "refs/heads/c/d",
        new: Some("<head>"),
        old: "<zero>",
        only: &["packed-df"],
        // A packed D/F neighbour is git's to refuse.
    },
    Case {
        label: "create refs/mdkg/backup/parent/0 under packed parent",
        name: "refs/mdkg/backup/parent/0",
        new: Some("<head>"),
        old: "<zero>",
        only: &["packed-df"],
        // A packed D/F neighbour is git's to refuse.
    },
    Case {
        label: "create refs/mdkg/backup/kid over packed kid/0",
        name: "refs/mdkg/backup/kid",
        new: Some("<head>"),
        old: "<zero>",
        only: &["packed-df"],
        // A packed D/F neighbour is git's to refuse.
    },
    Case {
        label: "create-only main at its own tip",
        name: "refs/heads/main",
        new: Some("<head>"),
        old: "<zero>",
        only: &[],
    },
    Case {
        label: "create-only main elsewhere",
        name: "refs/heads/main",
        new: Some("<parent>"),
        old: "<zero>",
        only: &[],
    },
    Case {
        label: "update main",
        name: "refs/heads/main",
        new: Some("<parent>"),
        old: "<head>",
        only: &[],
    },
    Case {
        label: "update main from a stale tip",
        name: "refs/heads/main",
        new: Some("<head>"),
        old: "<parent>",
        only: &[],
    },
    Case {
        label: "create refs/mdkg/x",
        name: "refs/mdkg/x",
        new: Some("<head>"),
        old: "<zero>",
        only: &[],
    },
    Case {
        label: "create refs/heads/fresh",
        name: "refs/heads/fresh",
        new: Some("<head>"),
        old: "<zero>",
        only: &[],
    },
    Case {
        label: "delete loose refs/heads/loose",
        name: "refs/heads/loose",
        new: None,
        old: "<parent>",
        only: &[],
    },
    Case {
        label: "delete packed refs/heads/twin",
        name: "refs/heads/twin",
        new: None,
        old: "<parent>",
        only: &[],
    },
    Case {
        label: "update HEAD",
        name: "HEAD",
        new: Some("<head>"),
        old: "<head>",
        only: &[],
    },
];

/// The cases the global and system variants rerun: those whose ref log
/// those scopes decide.
const SCOPED: &[&str] = &[
    "update main",
    "create refs/mdkg/x",
    "create refs/heads/fresh",
];

fn fill(s: &str, repo: &Repo, facts: &Facts) -> Option<String> {
    Some(match s {
        "<head>" => facts.head.clone()?,
        "<parent>" => facts.parent.clone()?,
        "<zero>" => "0".repeat(repo.hex_len()),
        other => other.to_owned(),
    })
}

fn hash_kind(repo: &Repo) -> gix::hash::Kind {
    gix::hash::Kind::from_hex_len(repo.hex_len()).expect("fixture hash kind")
}

fn wall_second() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("wall clock")
        .as_secs()
}

fn timed<T>(call: impl FnOnce() -> T) -> (T, RangeInclusive<u64>) {
    let before = wall_second();
    let result = call();
    (result, before..=wall_second())
}

fn assert_current(seconds: &str, bounds: &RangeInclusive<u64>) {
    let seconds = seconds.parse().expect("commit timestamp");
    assert!(
        bounds.contains(&seconds),
        "{seconds} is outside the call's seconds {bounds:?}"
    );
}

#[test]
fn commit_timestamp_must_be_within_the_call() {
    let bounds = 100..=102;
    assert_current("100", &bounds);
    assert_current("102", &bounds);
    for outside in ["99", "103"] {
        assert!(std::panic::catch_unwind(|| assert_current(outside, &bounds)).is_err());
    }
}

// Git recorded the objects at a fixed second. Check the produced object's
// actual id and time before hashing the same bytes at the recorded second.
fn canonical_commit(repo: &Repo, id: &str, bounds: &RangeInclusive<u64>) -> String {
    use gix::objs::FindExt as _;
    let oid = gix::ObjectId::from_hex(id.as_bytes()).expect("commit id");
    let hash = hash_kind(repo);
    let odb = gix::odb::at(repo.common.join("objects"), hash).expect("object store");
    let mut bytes = Vec::new();
    let object = odb.find(&oid, &mut bytes).expect("the new commit object");
    assert_eq!(object.kind, gix::objs::Kind::Commit);
    let compute =
        |data| gix::objs::compute_hash(hash, gix::objs::Kind::Commit, data).expect("commit hash");
    assert_eq!(
        compute(object.data),
        oid,
        "commit bytes must match the reported id"
    );

    let contents = std::str::from_utf8(object.data).expect("the fixture commit is UTF-8");
    let (header, message) = contents
        .split_once("\n\n")
        .expect("a commit header and message");
    let mut canonical = String::new();
    for line in header.lines() {
        if line.starts_with("author ") || line.starts_with("committer ") {
            let (identity_and_time, zone) = line.rsplit_once(' ').expect("commit zone");
            let (identity, seconds) = identity_and_time.rsplit_once(' ').expect("commit time");
            assert_current(seconds, bounds);
            canonical.push_str(&format!("{identity} 1700000000 {zone}\n"));
        } else {
            canonical.push_str(line);
            canonical.push('\n');
        }
    }
    canonical.push('\n');
    canonical.push_str(message);
    compute(canonical.as_bytes()).to_string()
}

pub fn refs(repo: &gix::Repository) -> String {
    let platform = repo.references().expect("ref store");
    let mut lines = Vec::new();
    for mut reference in platform.all().expect("refs").filter_map(Result::ok) {
        let name = lossless(reference.name().as_bstr());
        let target = match reference.target() {
            gix::refs::TargetRef::Symbolic(name) => lossless(name.as_bstr()),
            gix::refs::TargetRef::Object(_) => String::new(),
        };
        if let Ok(id) = reference.follow_to_object() {
            lines.push(format!("{name} {id} {target}\n"));
        }
    }
    lines.sort();
    lines.concat()
}

/// Raw file contents, mode and symlink targets. A commit may change the
/// index and refs, but leaves the named and unrelated worktree files alone.
fn file_snapshot(
    root: &Path,
    worktree: bool,
) -> std::collections::BTreeMap<std::path::PathBuf, (u32, Vec<u8>)> {
    fn visit(
        root: &Path,
        dir: &Path,
        worktree: bool,
        files: &mut std::collections::BTreeMap<std::path::PathBuf, (u32, Vec<u8>)>,
    ) {
        for entry in fs::read_dir(dir).expect("snapshot folder") {
            let entry = entry.expect("snapshot entry");
            if worktree && dir == root && entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).expect("snapshot metadata");
            let data = if metadata.is_symlink() {
                fs::read_link(&path)
                    .expect("snapshot link")
                    .into_os_string()
                    .into_encoded_bytes()
            } else if metadata.is_dir() {
                visit(root, &path, worktree, files);
                continue;
            } else {
                fs::read(&path).expect("snapshot file")
            };
            let rel = path.strip_prefix(root).expect("snapshot-relative path");
            files.insert(
                rel.to_owned(),
                (metadata.permissions().mode() & 0o170111, data),
            );
        }
    }
    let mut files = std::collections::BTreeMap::new();
    visit(root, root, worktree, &mut files);
    files
}

/// Every ref, and every ref log's entries without who and when.
pub fn state(repo: &Repo) -> String {
    let refs = if repo.traits.unopenable {
        String::new()
    } else if repo.traits.reftable {
        let original = super::corpus::get()
            .root
            .join(repo.name)
            .join(".git/reftable");
        assert_eq!(
            file_snapshot(&original, false),
            file_snapshot(&repo.common.join("reftable"), false),
            "the unsupported reftable store was changed"
        );
        super::fixtures::input(repo.name, "state refs")
            .expect("recorded reftable refs")
            .to_owned()
    } else {
        gix::open(&repo.common).map_or_else(|_| String::new(), |repo| refs(&repo))
    };
    ref_state(repo, &refs)
}

pub(super) fn ref_state(repo: &Repo, refs: &str) -> String {
    let mut out = format!("refs:\n{refs}");
    // A lock left behind (a ref's, packed-refs', the index's) shows, so a
    // write that leaks one fails even where both sides then refuse.
    let mut locks = Vec::new();
    collect_locks(&repo.common, &repo.common, &mut locks);
    if repo.git_dir != repo.common && !repo.git_dir.starts_with(&repo.common) {
        collect_locks(&repo.git_dir, &repo.git_dir, &mut locks);
    }
    locks.sort();
    out.push_str("locks:\n");
    for lock in locks {
        out.push_str(&lock);
        out.push('\n');
    }
    let mut logs = Vec::new();
    collect_logs(
        &repo.common.join("logs"),
        &repo.common.join("logs"),
        &mut logs,
    );
    logs.sort();
    out.push_str("logs:\n");
    out.push_str(&logs.join("\n"));
    out
}

/// Every `*.lock` file under a git folder, its object store aside.
fn collect_locks(base: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == base.join("objects") {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            collect_locks(base, &path, out);
        } else if path.extension().is_some_and(|e| e == "lock") {
            out.push(lossless(
                path.strip_prefix(base)
                    .unwrap_or(&path)
                    .as_os_str()
                    .as_bytes(),
            ));
        }
    }
}

/// The loose objects (`objects/??/*`), by id, sorted.
fn loose_objects(repo: &Repo) -> Vec<String> {
    let mut ids = Vec::new();
    let objects = repo.common.join("objects");
    for dir in fs::read_dir(&objects).into_iter().flatten().flatten() {
        let name = lossless(dir.file_name().as_bytes());
        if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        for file in fs::read_dir(dir.path()).into_iter().flatten().flatten() {
            ids.push(format!("{name}{}", lossless(file.file_name().as_bytes())));
        }
    }
    ids.sort();
    ids
}

fn collect_logs(base: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_logs(base, &path, out);
            continue;
        }
        // Every byte: a log that isn't UTF-8 still compares.
        let text = lossless(&fs::read(&path).unwrap_or_default());
        let entries: Vec<String> = text
            .lines()
            .map(|l| {
                let ids: Vec<&str> = l.splitn(3, ' ').take(2).collect();
                let message = l.split_once('\t').map(|(_, m)| m).unwrap_or_default();
                format!("{} {message}", ids.join(" "))
            })
            .collect();
        out.push(format!(
            "{}: {}",
            lossless(
                path.strip_prefix(base)
                    .unwrap_or(&path)
                    .as_os_str()
                    .as_bytes()
            ),
            entries.join(" | ")
        ));
    }
}

pub fn run_update(corpus: &Corpus, report: &mut Report, home: Home) {
    for repo in &corpus.repos {
        let facts = Facts::of(repo);
        for case in CASES {
            // A case of one layout's refs (`only`), or one whose ref log
            // the variant's scope doesn't decide, isn't this probe's.
            if (!case.only.is_empty() && !case.only.contains(&repo.name))
                || (home != Home::Plain && !SCOPED.contains(&case.label))
            {
                continue;
            }
            let label = format!("{}: {}", home.name(), case.label);
            let filled = (
                fill(case.old, repo, &facts),
                case.new.map(|n| fill(n, repo, &facts)),
            );
            let (old, new) = match filled {
                (Some(old), None) => (old, None),
                (Some(old), Some(Some(new))) => (old, Some(new)),
                _ => {
                    report.exclude(
                        "plumbing::update_ref",
                        repo,
                        &label,
                        "the repository has no HEAD commit or no parent of it to name",
                    );
                    continue;
                }
            };
            let ours_copy = repo.copy("ours");

            let a = &ours_copy.repo;
            let before = file_snapshot(&a.common, false);
            let observed = observe(|| {
                match mdkg_git::plumbing::update_ref(
                    &a.common,
                    case.name,
                    new.as_deref(),
                    &old,
                    Some("parity"),
                    Some(&ident()),
                ) {
                    Ok(mdkg_git::plumbing::Updated::Done) => {
                        Some(Outcome::Value(format!("made\n{}", state(a))))
                    }
                    Ok(mdkg_git::plumbing::Updated::Git) => {
                        assert!(
                            file_snapshot(&a.common, false) == before,
                            "{label}: update-ref changed files before handoff"
                        );
                        None
                    }
                    Err(_) => Some(Outcome::Value(format!("refused\n{}", state(a)))),
                }
            });
            report.recorded("plumbing::update_ref", repo, &label, observed);
        }
    }
}

struct CommitCase {
    label: &'static str,
    tree: &'static str,
    parents: &'static [&'static str],
    message: &'static str,
    ident: fn() -> mdkg_git::plumbing::Ident,
}

fn west() -> mdkg_git::plumbing::Ident {
    mdkg_git::plumbing::Ident {
        offset_minutes: -300,
        ..ident()
    }
}

fn padded() -> mdkg_git::plumbing::Ident {
    mdkg_git::plumbing::Ident {
        name: " Parity.".to_owned(),
        ..ident()
    }
}

const COMMITS: &[CommitCase] = &[
    CommitCase {
        label: "one parent",
        tree: "<tree>",
        parents: &["<head>"],
        message: "parity\n",
        ident,
    },
    CommitCase {
        label: "no parent, no final newline",
        tree: "<tree>",
        parents: &[],
        message: "parity",
        ident,
    },
    CommitCase {
        label: "two parents, west of UTC, not ASCII",
        tree: "<tree>",
        parents: &["<head>", "<parent>"],
        message: "pärity\n\nTask: x\n",
        ident: west,
    },
    CommitCase {
        label: "an identity git would trim",
        tree: "<tree>",
        parents: &["<head>"],
        message: "parity\n",
        ident: padded,
    },
    CommitCase {
        label: "a commit for a tree",
        tree: "<head>",
        parents: &[],
        message: "parity\n",
        ident,
    },
];

fn commit_fill(s: &str, facts: &Facts) -> Option<String> {
    match s {
        "<tree>" => facts.tree.clone(),
        "<head>" => facts.head.clone(),
        "<parent>" => facts.parent.clone(),
        other => Some(other.to_owned()),
    }
}

/// The clock is checked independently. The fixed zone's offset is from Git.
fn stamp(repo: &Repo, report: &mut Report) {
    let ours = observe(|| {
        let (stamp, bounds) = timed(mdkg_git::plumbing::ident::Stamp::now);
        stamp.map(|now| {
            let rendered = now.render();
            let (seconds, zone) = rendered.split_once(' ').expect("seconds and zone");
            assert_current(seconds, &bounds);
            Outcome::Value(format!("{zone} now"))
        })
    });
    report.recorded(
        "plumbing::ident::Stamp::now",
        repo,
        "now, TZ Etc/GMT+7",
        ours,
    );
}

/// git -c user.useConfigOnly=true var GIT_COMMITTER_IDENT, with the
/// case's `GIT_COMMITTER_NAME` and `GIT_COMMITTER_EMAIL` (unset when
/// `None`) and global file (no global file, as `GIT_CONFIG_GLOBAL=/dev/null`
/// names, when `None`). Compare the identity and zone, omitting now.
fn configured_identity(repo: &Repo, report: &mut Report) {
    use mdkg_git::plumbing::ident::{CommitConfig, configured};

    const GLOBAL: &str = "[user]\nname = Global User\nemail = user@example.invalid\n[committer]\nemail = committer@example.invalid\n";
    const ENV_NAME: Option<&str> = Some("Env User");
    const ENV_EMAIL: Option<&str> = Some("env@example.invalid");
    let copy = repo.copy("configured-ident");
    let mut local = fs::OpenOptions::new()
        .append(true)
        .open(copy.repo.common.join("config"))
        .expect("local config");
    writeln!(local, "\n[user]\nname = Local User").expect("set local user name");
    let global = copy.dir.join("caller.gitconfig");
    let cases = [
        ("no configured email", Some(""), None, None),
        (
            "local user name and global committer email",
            Some(GLOBAL),
            None,
            None,
        ),
        (
            "environment committer over the configured one",
            Some(GLOBAL),
            ENV_NAME,
            ENV_EMAIL,
        ),
        (
            "environment committer name and configured email",
            Some(GLOBAL),
            ENV_NAME,
            None,
        ),
        (
            "environment committer email and configured name",
            Some(GLOBAL),
            None,
            ENV_EMAIL,
        ),
        (
            "no global file and an environment committer",
            None,
            ENV_NAME,
            ENV_EMAIL,
        ),
        (
            "no global file and no environment committer",
            None,
            None,
            None,
        ),
        (
            "empty environment committer name",
            Some(GLOBAL),
            Some(""),
            None,
        ),
        (
            "whitespace-padded environment committer name",
            Some(GLOBAL),
            Some(" Pat Example "),
            ENV_EMAIL,
        ),
        (
            "padded and punctuated environment committer",
            Some(GLOBAL),
            Some(" ,\"Pat Example\";: "),
            Some(" <pat@example.invalid> "),
        ),
        (
            "environment committer name ending in a period",
            Some(GLOBAL),
            Some("Pat Example Jr."),
            ENV_EMAIL,
        ),
        (
            "padded environment committer name ending in a period",
            Some(GLOBAL),
            Some(" Pat Example Jr., "),
            ENV_EMAIL,
        ),
        (
            "crud-only environment committer name",
            Some(GLOBAL),
            Some(" ,:;<> "),
            None,
        ),
        (
            "quotes-and-punctuation-only environment committer name",
            Some(GLOBAL),
            Some(" \"'\\,:; "),
            None,
        ),
    ];
    for (label, config, name, email) in cases {
        if let Some(config) = config {
            fs::write(&global, config).expect("set caller config");
        }
        let settings = CommitConfig {
            files: config.map(|_| global.clone()).into_iter().collect(),
            committer_name: name.map(Into::into),
            committer_email: email.map(Into::into),
            ..Default::default()
        };
        let ours = observe_answer(|| {
            Outcome::from_result(configured(copy.repo.dir(), &settings), |id| {
                Outcome::Value(format!(
                    "{} <{}> (offset {} min)",
                    id.name, id.email, id.offset_minutes
                ))
            })
        });
        report.recorded("plumbing::ident::configured", repo, label, ours);
    }
}

pub fn run_commit(corpus: &Corpus, report: &mut Report) {
    let plain = corpus
        .repos
        .iter()
        .find(|r| r.name == "plain")
        .expect("plain repository");
    stamp(plain, report);
    configured_identity(plain, report);
    for repo in &corpus.repos {
        let facts = Facts::of(repo);
        for case in COMMITS {
            let filled = commit_fill(case.tree, &facts).zip(
                case.parents
                    .iter()
                    .map(|p| commit_fill(p, &facts))
                    .collect::<Option<Vec<_>>>(),
            );
            let Some((tree, parents)) = filled else {
                report.exclude(
                    "plumbing::commit_tree",
                    repo,
                    case.label,
                    "the repository has no HEAD commit, tree or parent to name",
                );
                continue;
            };
            let copy = repo.copy("commit");
            let at = &copy.repo;
            let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
            let who = (case.ident)();
            let made = observe(|| {
                let (result, bounds) = timed(|| {
                    mdkg_git::plumbing::commit_tree(&at.common, &tree, &parents, case.message, &who)
                });
                match result {
                    Ok(Some(id)) => Some(Outcome::Value(canonical_commit(at, &id, &bounds))),
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                }
            });

            report.recorded("plumbing::commit_tree", repo, case.label, made);
        }
    }
}

/// The committer a prepared commit holds, east of UTC so its zone shows.
fn prepared_ident() -> mdkg_git::plumbing::Ident {
    mdkg_git::plumbing::Ident {
        name: "Prepared".to_owned(),
        email: "prepared@example.invalid".to_owned(),
        offset_minutes: 330,
        reflog_seconds: None,
    }
}

/// What a write left in a copy: the answer, every ref, log and lock, and
/// the loose objects it added.
fn rebuilt(answer: &str, repo: &Repo, before: &[String]) -> String {
    let added: Vec<String> = loose_objects(repo)
        .into_iter()
        .filter(|id| !before.contains(id))
        .collect();
    format!(
        "{answer}\n{}\nnew objects: {}",
        state(repo),
        added.join(" ")
    )
}

/// `rebuild_prepared_commit` against `git commit-tree` with the prepared
/// commit's committer as author and committer (its zone), at the second
/// mdkg-git wrote: the commit id (so its bytes), and each copy's refs,
/// logs, locks and new loose objects. Under [`Home::Dated`] the ambient
/// dates are set; the rebuild must not take them (nor hand off to git, as
/// commit_tree does there).
pub fn run_rebuild(corpus: &Corpus, report: &mut Report, home: Home) {
    let who = prepared_ident();
    for repo in &corpus.repos {
        let facts = Facts::of(repo);
        for case in COMMITS {
            let label = format!("{}: {}", home.name(), case.label);
            let filled = commit_fill(case.tree, &facts).zip(
                case.parents
                    .iter()
                    .map(|p| commit_fill(p, &facts))
                    .collect::<Option<Vec<_>>>(),
            );
            let Some((tree, parents)) = filled else {
                report.exclude(
                    "plumbing::rebuild_prepared_commit",
                    repo,
                    &label,
                    "the repository has no HEAD commit, tree or parent to name",
                );
                continue;
            };
            let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
            let prepared = format!(
                "tree {tree}\nauthor Other <other@example.invalid> 1 +0000\ncommitter {} <{}> \
                 1600000000 +0530\n\nprepared\n",
                who.name, who.email
            );
            let copy = repo.copy("rebuild");
            let a = &copy.repo;
            let before_a = loose_objects(a);
            let made = observe(|| {
                let (result, bounds) = timed(|| {
                    mdkg_git::plumbing::rebuild_prepared_commit(
                        &a.common,
                        &tree,
                        &parents,
                        case.message,
                        prepared.as_bytes(),
                    )
                });
                match result {
                    Ok(Some(id)) => {
                        let canonical = canonical_commit(a, &id, &bounds);
                        Some(Outcome::Value(
                            rebuilt(&id, a, &before_a).replace(&id, &canonical),
                        ))
                    }
                    Ok(None) => None,
                    Err(e) => Some(Outcome::Refused(e.to_string())),
                }
            });

            // A tree that isn't one is git's to refuse (commit_tree's list).

            report.recorded("plumbing::rebuild_prepared_commit", repo, &label, made);
        }
    }
}

/// One named-path commit: a change made in the worktree, then the paths
/// committed.
pub(super) struct NamedCase {
    pub label: &'static str,
    pub change: fn(&Path),
    pub paths: &'static [&'static str],
}

pub(super) const NAMED: &[NamedCase] = &[
    NamedCase {
        label: "a changed a.md",
        change: |top| fs::write(top.join("a.md"), b"named\n").expect("a.md"),
        paths: &["a.md"],
    },
    NamedCase {
        label: "a deleted a.md",
        change: |top| fs::remove_file(top.join("a.md")).expect("a.md"),
        paths: &["a.md"],
    },
    NamedCase {
        label: "an unchanged a.md",
        change: |_| {},
        paths: &["a.md"],
    },
    // The later path sub/b.md holds a CR and sends the commit to git.
    NamedCase {
        label: "a.md and a sub/b.md with a CR",
        change: |top| {
            fs::write(top.join("a.md"), b"named\n").expect("a.md");
            fs::create_dir_all(top.join("sub")).expect("sub");
            fs::write(top.join("sub/b.md"), b"one\r\ntwo\r\n").expect("sub/b.md");
        },
        paths: &["a.md", "sub/b.md"],
    },
    NamedCase {
        label: "a.md and sub/b.md",
        change: |top| fs::write(top.join("a.md"), b"named\n").expect("a.md"),
        paths: &["a.md", "sub/b.md"],
    },
];

/// What a hand-off that left the candidate copy changed answers.
pub const WROTE_BEFORE: &str = "wrote before handing off to git";
/// The hand-off object probe's label suffix, and its line for a blob of a
/// path named before the first one holding a CR.
pub const OBJECTS_AT_HAND_OFF: &str = "loose objects at the hand-off";
pub const EARLIER_BLOB: &str = "blob of an earlier path: ";

/// The refusal object probe's label suffix, and its line for a blob of a
/// path named before the first one that isn't in the worktree.
pub const OBJECTS_AT_REFUSAL: &str = "loose objects at the refusal";
pub const BEFORE_MISSING_BLOB: &str = "blob of a path before a missing one: ";

/// Where commit_at stopped short of a commit.
#[derive(Clone, Copy)]
enum Stop {
    /// It answered `Stopped::Unsupported` (the harness's hand-off to
    /// git): the paths before the first holding a CR are its earlier ones.
    HandOff,
    /// It refused: the paths before the first one not in the worktree.
    Refusal,
}

/// After `commit_at` stopped short of a commit: the loose objects it
/// left in the candidate copy beyond `before`, against git, which leaves
/// none. Each extra object is named a blob of one of the case's paths
/// before the one it stopped at ([`Stop`]), or any other object.
fn stray_objects(
    report: &mut Report,
    repo: &Repo,
    case: &NamedCase,
    a: &Repo,
    before: &[String],
    stop: Stop,
    ran_git: bool,
) {
    let Some(top) = a.top.as_deref() else {
        return;
    };
    let (suffix, prefix) = match stop {
        Stop::HandOff => (OBJECTS_AT_HAND_OFF, EARLIER_BLOB),
        Stop::Refusal => (OBJECTS_AT_REFUSAL, BEFORE_MISSING_BLOB),
    };
    let stopped_at = |p: &str| match stop {
        Stop::HandOff => fs::read(top.join(p)).is_ok_and(|d| d.contains(&b'\r')),
        Stop::Refusal => fs::symlink_metadata(top.join(p)).is_err(),
    };
    let first = case.paths.iter().position(|p| stopped_at(p)).unwrap_or(0);
    let earlier: Vec<(String, &str)> = case.paths[..first]
        .iter()
        .filter_map(|p| {
            let bytes = fs::read(top.join(p)).ok()?;
            let id =
                gix::objs::compute_hash(hash_kind(repo), gix::objs::Kind::Blob, &bytes).ok()?;
            Some((id.to_string(), *p))
        })
        .collect();
    let lines: Vec<String> = loose_objects(a)
        .into_iter()
        .filter(|id| !before.contains(id))
        .map(|id| match earlier.iter().find(|(blob, _)| *blob == id) {
            Some((_, path)) => format!("{prefix}{path} {id}"),
            None => format!("object {id}"),
        })
        .collect();
    report.recorded(
        "commit::commit_at",
        repo,
        &format!("{}: {suffix}", case.label),
        Observed {
            outcome: Some(Outcome::Value(lines.join("\n"))),
            ran_git,
            blocked_git: false,
        },
    );
}

/// The label of the probe that a refusal left the copy as it was.
pub const REFUSAL_LEFT: &str = "a refusal leaves the copy as it was";

/// A copy's state for [`refusal_left`]: HEAD, the index, the status,
/// every ref, log and lock ([`committed`], its verdict line set aside).
/// Its loose objects are the refusal's own probe ([`stray_objects`]).
fn refusal_state(committed: &str) -> String {
    committed
        .split_once('\n')
        .map_or("", |(_, rest)| rest)
        .to_owned()
}

/// After commit_at refused: the copy holds what it held before the
/// call (no lock, ref, log, index entry or object added). No gap row
/// excuses it, so a gap on the refusal's verdict (NEW_NONUTF8_HEAD) can't
/// carry a write left behind with it.
pub fn refusal_left(report: &mut Report, repo: &Repo, case: &str, before: &str, after: &str) {
    report.check_unexcused(
        "commit::commit_at",
        repo,
        &format!("{case}: {REFUSAL_LEFT}"),
        after,
        before,
    );
}

/// Every per-worktree HEAD file's bytes (the main worktree's and each
/// linked one's), by its path under the common folder: `cat-file commit
/// HEAD` shows nothing for an unborn branch, so a HEAD sent to another
/// one shows only here.
pub(super) fn head_files(repo: &Repo) -> String {
    let mut files = vec![repo.common.join("HEAD"), repo.git_dir.join("HEAD")];
    for linked in fs::read_dir(repo.common.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
    {
        files.push(linked.path().join("HEAD"));
    }
    files.sort();
    files.dedup();
    files
        .iter()
        .map(|f| {
            let name = f.strip_prefix(&repo.common).unwrap_or(f);
            let bytes = fs::read(f).map_or_else(|_| "none".to_owned(), |b| lossless(&b));
            // Keep raw HEAD files distinct from the reflog keys in committed().
            format!("  {}: {bytes}", lossless(name.as_os_str().as_bytes()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub const HEAD_FILES_SECTION: &str = "\nHEAD files:\n";

/// What a named-path commit left, including every HEAD file's bytes.
pub fn kept(repo: &Repo, made: &str) -> String {
    format!(
        "{}{HEAD_FILES_SECTION}{}",
        committed(repo, made),
        head_files(repo)
    )
}

/// What a named-path commit left: whether one was made, HEAD's commit
/// without its times (tree, parents, who and zone, message), the index,
/// the worktree's status, and every ref and ref log.
fn committed(repo: &Repo, made: &str) -> String {
    if repo.top.is_none() {
        return made.to_owned();
    }
    let body = gix::open(repo.dir())
        .ok()
        .and_then(|git| git.head_commit().ok().map(|commit| commit.data.clone()))
        .unwrap_or_default();
    let index = gix::index::File::at(
        repo.git_dir.join("index"),
        hash_kind(repo),
        false,
        gix::index::decode::Options::default(),
    );
    let mut entries = String::new();
    if let Ok(index) = index
        && !repo.traits.unopenable
    {
        for entry in index.entries() {
            use std::fmt::Write as _;
            let name = gix::quote::ansi_c::quote(entry.path(&index));
            writeln!(
                entries,
                "{:06o} {} {}\t{}",
                entry.mode.bits(),
                entry.id,
                entry.stage_raw(),
                lossless(name.as_ref())
            )
            .expect("index entry");
        }
    }
    format!(
        "{made}\nHEAD:\n{}\nindex:\n{entries}{}",
        commit_body(&body),
        state(repo)
    )
}

pub(super) fn commit_body(body: &[u8]) -> String {
    lossless(body)
        .lines()
        .map(|line| {
            if line.starts_with("author ") || line.starts_with("committer ") {
                match line.rsplitn(3, ' ').collect::<Vec<_>>().as_slice() {
                    [zone, _seconds, who] => format!("{who} {zone}"),
                    _ => line.to_owned(),
                }
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// git's named-path commit of `paths`, made through [`commit_at`]: at
/// the head the worktree `top` is on, each path a write, or a delete when
/// it's gone from the worktree, every operation allowed.
fn named_commit(
    top: &Path,
    paths: &[&str],
    who: &mdkg_git::plumbing::Ident,
) -> Result<mdkg_git::commit::Committed, Stopped> {
    let expected = mdkg_git::commit::expected_head(top)?;
    let named: Vec<Named> = paths
        .iter()
        .map(|p| Named {
            path: p.into(),
            op: if fs::symlink_metadata(top.join(p)).is_ok() {
                Op::Write
            } else {
                Op::Delete
            },
        })
        .collect();
    let request = Request {
        expected: &expected,
        named: &named,
        message: "named\n",
        ident: who,
        max_bytes: u64::MAX,
        require_changed_tree: false,
    };
    commit_at(top, &request, &mut |_| Ok(()), &mut |_| Ok(()))
}

pub fn run_named(corpus: &Corpus, report: &mut Report) {
    for repo in &corpus.repos {
        for case in NAMED {
            let ours_copy = repo.copy("ours");

            let a = &ours_copy.repo;
            let Some(top_a) = a.top.as_deref() else {
                report.exclude(
                    "commit::commit_at",
                    repo,
                    case.label,
                    "a bare repository has no worktree files to name",
                );
                continue;
            };
            if !top_a.join("a.md").exists() && case.label != "an unchanged a.md" {
                report.exclude(
                    "commit::commit_at",
                    repo,
                    case.label,
                    "the worktree has no a.md to change",
                );
                continue;
            }
            (case.change)(top_a);
            let who = ident();
            // What the candidate copy holds before the call: a hand-off to
            // git must leave it so. Its loose objects have their own
            // probe ([`stray_objects`]).
            let pristine = kept(a, "handed to git");
            let pristine_objects = loose_objects(a);
            let worktree_before = file_snapshot(top_a, true);
            let observed = observe(|| {
                let (result, bounds) = timed(|| named_commit(top_a, case.paths, &who));
                match result {
                    Ok(c) => {
                        let result = if let Some(id) = c.commit {
                            let snapshot = kept(a, "made");
                            snapshot.replace(&id, &canonical_commit(a, &id, &bounds))
                        } else {
                            kept(a, "unchanged")
                        };
                        Some(Outcome::Value(result))
                    }
                    Err(Stopped::Unsupported(_)) => {
                        let after = kept(a, "handed to git");
                        (after != pristine)
                            .then(|| Outcome::Value(format!("{WROTE_BEFORE}\n{after}")))
                    }
                    Err(Stopped::Refused(_) | Stopped::Failed(_)) => {
                        Some(Outcome::Value(kept(a, "refused")))
                    }
                    // No case fails a swap: a partial transaction fails the case.
                    Err(Stopped::Unsettled(left)) => panic!("an unsettled swap: {left}"),
                }
            });
            let handed_off = observed.outcome.is_none();
            let refused =
                matches!(&observed.outcome, Some(Outcome::Value(v)) if v.starts_with("refused\n"));
            let ran_git = observed.ran_git;
            assert_eq!(
                file_snapshot(top_a, true),
                worktree_before,
                "{} | {}: named commit changed worktree files",
                repo.name,
                case.label
            );
            report.recorded("commit::commit_at", repo, case.label, observed);
            if handed_off {
                stray_objects(
                    report,
                    repo,
                    case,
                    a,
                    &pristine_objects,
                    Stop::HandOff,
                    true,
                );
            }
            if refused {
                let after = refusal_state(&kept(a, "refused"));
                refusal_left(report, repo, case.label, &refusal_state(&pristine), &after);
                stray_objects(
                    report,
                    repo,
                    case,
                    a,
                    &pristine_objects,
                    Stop::Refusal,
                    ran_git,
                );
            }
        }
    }
}

/// An unsupported encoding hands off. Held index and branch locks both
/// refuse. Every exit must leave the candidate copy byte-for-byte the same
/// in its worktree state and object inventory.
pub fn run_named_preflight(corpus: &Corpus, report: &mut Report) {
    let primitive = "commit::commit_at";
    let who = ident();
    for repo in corpus
        .repos
        .iter()
        .filter(|r| matches!(r.name, "plain" | "sha256"))
    {
        for (label, held_lock) in [
            ("non-UTF-8 commit encoding", None),
            ("held index lock", Some("index.lock")),
            ("held branch lock", Some("refs/heads/main.lock")),
        ] {
            let ours = repo.copy("ours");

            let a = &ours.repo;
            fs::write(a.dir().join("a.md"), b"named preflight\n").expect("a.md");
            if let Some(lock) = held_lock {
                fs::write(a.git_dir.join(lock), b"another writer\n").expect("held lock");
            } else {
                use std::io::Write as _;
                let mut config = fs::OpenOptions::new()
                    .append(true)
                    .open(a.common.join("config"))
                    .expect("the fixture config");
                config
                    .write_all(b"[i18n]\n\tcommitEncoding = ISO-8859-1\n")
                    .expect("the fixture encoding");
            }
            let worktree_before = file_snapshot(a.dir(), true);
            let before = kept(a, "before");
            let objects = loose_objects(a).join("\n");
            // "handed to git" is the harness's name for Unsupported: git's
            // answer by construction. The primitive starts no git.
            let actual = match named_commit(a.dir(), &["a.md"], &who) {
                Err(Stopped::Unsupported(_)) => "handed to git",
                Err(Stopped::Refused(_) | Stopped::Failed(_)) => "refused",
                Err(Stopped::Unsettled(left)) => panic!("an unsettled swap: {left}"),
                Ok(_) => "answered in process",
            };

            let expected = if held_lock.is_some() {
                "refused"
            } else {
                "handed to git"
            };
            assert_eq!(
                file_snapshot(a.dir(), true),
                worktree_before,
                "{label}: preflight changed worktree files"
            );
            report.check_unexcused(primitive, repo, label, actual, expected);
            report.check_unexcused(
                primitive,
                repo,
                &format!("{label}: git's verdict"),
                if actual == "handed to git" {
                    "made"
                } else {
                    actual
                },
                if held_lock.is_some() {
                    "refused"
                } else {
                    "made"
                },
            );
            report.check_unexcused(
                primitive,
                repo,
                &format!("{label}: checkout state"),
                &kept(a, "before"),
                &before,
            );
            report.check_unexcused(
                primitive,
                repo,
                &format!("{label}: loose object inventory"),
                &loose_objects(a).join("\n"),
                &objects,
            );
        }
    }
}
