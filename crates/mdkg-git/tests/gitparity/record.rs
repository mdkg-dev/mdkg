//! Explicit record targets. Only these ignored tests launch Git.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use super::scrub::{self, Home};
use super::{corpus, fixtures, hist, objects, probe::lossless, worktree, writes};

const NATIVE_NAME: &[u8] = b"refs/heads/caf\xe9";

struct Scratch(PathBuf);

impl Scratch {
    fn new(mode: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-gitparity-record-{mode}-{}",
            std::process::id()
        ));
        fs::create_dir(&dir).expect("new scratch folder");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove recorder scratch folder");
    }
}

fn output_dir() -> PathBuf {
    let dir = std::env::var_os("MDKG_GITPARITY_RECORD")
        .expect("set MDKG_GITPARITY_RECORD to the output directory");
    let dir = PathBuf::from(dir);
    assert!(
        dir.is_absolute() && dir.is_dir(),
        "use an existing absolute output directory"
    );
    dir
}

fn save(dir: &Path, name: &str, bytes: &str) {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(name))
        .expect("a new fixture file")
        .write_all(bytes.as_bytes())
        .expect("write fixture");
}

fn git(repo: &corpus::Repo, args: &[&str], input: Option<&[u8]>) -> Output {
    let mut child = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH to Git"))
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_AUTHOR_NAME", "Parity")
        .env("GIT_AUTHOR_EMAIL", "parity@example.invalid")
        .env("GIT_COMMITTER_NAME", "Parity")
        .env("GIT_COMMITTER_EMAIL", "parity@example.invalid")
        .env("GIT_AUTHOR_DATE", "@1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "@1700000000 +0000")
        .arg("--no-replace-objects")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-C",
        ])
        .arg(repo.dir())
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Git for the explicit recorder");
    if let Some(input) = input {
        child
            .stdin
            .take()
            .expect("Git stdin")
            .write_all(input)
            .expect("Git request");
    }
    child.wait_with_output().expect("Git response")
}

fn checked(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "Git exited {:?}: {}",
        output.status,
        lossless(&output.stderr)
    );
    output.stdout
}

#[test]
#[ignore = "requires explicit Git recording on a filesystem that accepts non-UTF-8 names"]
fn record_non_utf8() {
    use std::fmt::Write as _;
    let output = output_dir();
    let scratch = Scratch::new("non-utf8");
    fs::write(scratch.0.join(OsStr::from_bytes(b"caf\xe9")), b"")
        .expect("filesystem must accept the literal byte name");
    let seed = scratch.0.join("seed");
    fs::create_dir(&seed).expect("seed folder");
    corpus::build_all(&seed);
    let mut cases = String::new();
    let mut receipts = String::new();
    for (n, case) in writes::NAMED.iter().enumerate() {
        let dir = scratch.0.join(n.to_string());
        corpus::copy_tree(&seed.join("nonutf8-head"), &dir.join("nonutf8-head"));
        let repo = corpus::recorded_repo(&dir, "nonutf8-head");
        assert!(
            !repo.common.join("reftable").exists(),
            "the recorder requires files refs"
        );
        let symbolic = checked(git(&repo, &["symbolic-ref", "HEAD"], None));
        assert_eq!(symbolic.strip_suffix(b"\n"), Some(NATIVE_NAME));
        (case.change)(repo.dir());

        let mut args = vec![
            "commit",
            "-q",
            "--only",
            "--no-verify",
            "--no-gpg-sign",
            "--cleanup=verbatim",
            "-F",
            "-",
            "--",
        ];
        args.extend_from_slice(case.paths);
        let result = git(&repo, &args, Some(b"named\n"));
        let code = result.status.code().expect("Git exit code");
        let id_path = repo.common.join(OsStr::from_bytes(NATIVE_NAME));
        let (verdict, id, body) = if code == 0 {
            let id = checked(git(&repo, &["rev-parse", "--verify", "HEAD"], None));
            let id = std::str::from_utf8(&id)
                .expect("Git commit id")
                .trim()
                .to_owned();
            assert_eq!(
                fs::read(&id_path).expect("Git's literal files-backend ref"),
                format!("{id}\n").as_bytes()
            );
            (
                "made",
                id,
                checked(git(&repo, &["cat-file", "commit", "HEAD"], None)),
            )
        } else {
            assert!(!id_path.exists(), "a refusal wrote the literal ref");
            ("refused", "-".to_owned(), Vec::new())
        };
        let index = checked(git(&repo, &["ls-files", "-s"], None));
        let refs = checked(git(
            &repo,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(symref)",
            ],
            None,
        ));
        let state = format!(
            "{verdict}\nHEAD:\n{}\nindex:\n{}{}{}{}",
            writes::commit_body(&body),
            lossless(&index),
            writes::ref_state(&repo, &lossless(&refs)),
            writes::HEAD_FILES_SECTION,
            writes::head_files(&repo)
        );
        writeln!(cases, "{}", fixtures::native_row(case.label, &state)).expect("case row");
        writeln!(receipts, "{}\t{code}\t{id}", case.label).expect("receipt row");
    }
    save(&output, "non-utf8-cases.tsv", &cases);
    save(&output, "non-utf8.tsv", &receipts);
}

#[test]
#[ignore = "requires explicit recording with Git 2.45 or newer and reftable support"]
fn record_batch() {
    use std::fmt::Write as _;
    let output = output_dir();
    let scratch = Scratch::new("batch");
    corpus::build_all(&scratch.0);
    let repo = corpus::recorded_repo(&scratch.0, "reftable");
    let object_ids = checked(git(
        &repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
        None,
    ));
    let object_ids = std::str::from_utf8(&object_ids).expect("Git object ids");
    let refs = checked(git(&repo, &["for-each-ref", "--format=%(refname)"], None));
    let refs = std::str::from_utf8(&refs).expect("reftable ref names");
    let requests: std::collections::BTreeSet<_> = objects::batch_requests(&repo)
        .chain(
            object_ids
                .lines()
                .chain(refs.lines())
                .chain(
                    hist::FULL_NAMES
                        .iter()
                        .copied()
                        .filter(|name| !name.starts_with('<')),
                )
                .flat_map(|id| [format!("info {id}\n"), format!("contents {id}\n")]),
        )
        .collect();
    let mut records = String::new();
    for request in requests {
        let bytes = checked(git(
            &repo,
            &["cat-file", "--batch-command"],
            Some(request.as_bytes()),
        ));
        writeln!(records, "{}\t{}\t.", hex(request.as_bytes()), hex(&bytes)).expect("batch row");
    }
    save(&output, "batch.tsv", &records);
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("hex byte");
    }
    output
}

/// The unborn repository's `status::walk::walk` rows for each status suite,
/// read as the live comparator read them before the fixtures (a171b6fab^):
/// `git status --porcelain=v1 -z --untracked-files=all --ignored --
/// <paths>`, run as mdkg-git runs git, in that home's scrubbed child,
/// answers whether it names a file (not a folder) as untracked or ignored.
/// Writes `unborn-unlisted.tsv` in `cases.tsv`'s shape.
#[test]
#[ignore = "requires explicit Git recording"]
fn record_unborn_unlisted() {
    use std::fmt::Write as _;
    const SUITES: [(Home, &str); 5] = [
        (Home::Plain, "status"),
        (Home::Command, "status_command"),
        (Home::Global, "status_global"),
        (Home::System, "status_system"),
        (Home::Xdg, "status_xdg"),
    ];
    let running = Home::current();
    let output = running.is_none().then(output_dir);
    let rows_of =
        |root: &Path, home: Home| root.join(format!("unborn-unlisted-{}.tsv", home.name()));
    let mut rows = String::new();
    for (home, suite) in SUITES {
        if running.is_some_and(|r| r != home) {
            continue;
        }
        scrub::run("record::record_unborn_unlisted", home, || {
            let corpus = corpus::get();
            let repo = corpus
                .repos
                .iter()
                .find(|r| r.name == "unborn")
                .expect("the unborn repository");
            let mut out = String::new();
            for paths in worktree::PATH_SETS {
                let mut args = vec![
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignored",
                    "--",
                ];
                args.extend_from_slice(paths);
                let status = mdkg_git::command(repo.dir())
                    .args(&args)
                    .run(None)
                    .expect("Git for the explicit recorder");
                let mut found = false;
                let mut records = checked(status)
                    .split(|b| *b == 0)
                    .filter(|r| !r.is_empty())
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>()
                    .into_iter();
                while let Some(r) = records.next() {
                    if r.len() < 4 {
                        continue;
                    }
                    if matches!(&r[..2], b"??" | b"!!") && !r.ends_with(b"/") {
                        found = true;
                    }
                    if matches!(r[0], b'R' | b'C') {
                        records.next();
                    }
                }
                writeln!(
                    out,
                    "{suite}\tstatus::walk::walk\tunborn\t{}: {}\tI\tV\t{found}\t.",
                    home.name(),
                    paths.join(",")
                )
                .expect("a row");
            }
            fs::write(rows_of(&corpus.root, home), out).expect("the child's rows");
        });
        if running.is_none() {
            let root = fs::canonicalize(corpus::root()).expect("the corpus folder");
            rows.push_str(&fs::read_to_string(rows_of(&root, home)).expect("the child's rows"));
        }
    }
    if let Some(output) = output {
        save(&output, "unborn-unlisted.tsv", &rows);
    }
}
