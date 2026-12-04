//! The gate on fixture repositories made with git: a credential planted
//! in a tracked file, an untracked file or a link's text fails; an
//! ignored or binary file isn't read; an exception excuses its file or
//! line, and one that excuses nothing fails. The recorded corpus
//! (mdkg-api's tests/fixtures/credentials/gate-corpus.json) runs here on
//! checkouts, links and FIFOs included.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::check_with;

/// A GitHub token, assembled so this file holds none.
fn token() -> String {
    concat!("gh", "p_").to_owned() + &"a1B2".repeat(9)
}

struct Repo(PathBuf);

impl Repo {
    fn new(name: &str) -> Repo {
        let base = std::env::temp_dir().join(format!("xtask-creds-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("repo")).unwrap();
        std::fs::write(base.join("machine.json"), "{}").unwrap();
        let repo = Repo(base.canonicalize().unwrap().join("repo"));
        crate::test_git::init_with(&repo.0, "main", &["--template="]);
        repo.write(".gitignore", "ignored/\n");
        repo.write("clean.txt", "nothing to see\n");
        repo.git(&["add", "."]);
        repo
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| name == "PATH"))
            .env("HOME", self.0.parent().unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .current_dir(&self.0)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}");
    }

    fn write(&self, name: &str, text: &str) {
        self.write_bytes(name, text.as_bytes());
    }

    fn write_bytes(&self, name: &str, bytes: &[u8]) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn check(&self) -> Result<(), String> {
        mdkg_git::fresh_reads();
        gate(&self.0)
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

/// The gate on a fixture checkout, with the machine profile beside it
/// (`machine.json`, empty unless a test writes one), never the operator's
/// (review 1 F4).
fn gate(root: &Path) -> Result<(), String> {
    let profile = root.parent().unwrap().join("machine.json");
    check_with(root, &|name| {
        (name == "MDKG_MACHINE_PROFILE").then(|| profile.clone().into_os_string())
    })
}

fn fails(root: &Path, why: &str) {
    mdkg_git::fresh_reads();
    let err = gate(root).expect_err(why);
    assert!(err.contains("credential gate failed"), "{why}: {err}");
}

#[test]
fn a_clean_tree_passes() {
    let repo = Repo::new("clean");
    repo.check().unwrap();
}

/// F4: the gate's limits come from the profile it is given: the fixture's
/// own, so a clean tree passes whatever the operator's profile says, and
/// a 12-byte cap there passes its 9-byte `.gitignore` and refuses its
/// 15-byte `clean.txt`.
#[test]
fn the_gate_reads_its_limits_from_the_profile_it_is_given() {
    let repo = Repo::new("profile");
    repo.check().unwrap();
    let profile = repo.0.parent().unwrap().join("machine.json");
    std::fs::write(&profile, r#"{"credential_max_file_bytes":12}"#).unwrap();
    let err = repo.check().expect_err("a 12-byte cap");
    assert!(
        err.contains("clean.txt: larger than the per-file cap of 12 bytes"),
        "{err}"
    );
}

#[test]
fn a_tracked_file_with_a_credential_fails() {
    let repo = Repo::new("tracked");
    repo.write("src/config.rs", &format!("let t = \"{}\";\n", token()));
    repo.git(&["add", "src/config.rs"]);
    fails(&repo.0, "a tracked credential");
}

#[test]
fn an_untracked_unignored_file_fails_and_an_ignored_one_is_not_read() {
    let repo = Repo::new("untracked");
    repo.write("ignored/notes.txt", &token());
    repo.check().unwrap();
    repo.write("notes.txt", &token());
    fails(&repo.0, "an untracked credential");
}

#[test]
fn a_binary_file_is_skipped() {
    let repo = Repo::new("binary");
    std::fs::write(
        repo.0.join("blob.bin"),
        [b"\0".as_slice(), token().as_bytes()].concat(),
    )
    .unwrap();
    repo.check().unwrap();
}

#[test]
fn exceptions_excuse_their_file_or_value_and_a_stale_one_fails() {
    let repo = Repo::new("exceptions");
    repo.write("fixture.txt", &format!("keep {}\n", token()));
    fails(&repo.0, "no exception yet");
    let owner = "task-01a20a36-4cc8-77a2-8ba9-232f9e5cb169";
    let value_entry = format!(
        "[[exception]]\npath = \"fixture.txt\"\nvalue = [\"gh\", \"p_{}\"]\nowner = \"{owner}\"\nexpires = 2099-01-01\nreason = \"a test fixture\"\n",
        "a1B2".repeat(9)
    );
    repo.write(mdkg_api::credentials::exceptions::FILE, &value_entry);
    repo.check().unwrap();
    // Another credential in the same file isn't excused.
    let other = concat!("gl", "pat-").to_owned() + &"z9Y8".repeat(6);
    repo.write("fixture.txt", &format!("keep {}\nalso {other}\n", token()));
    fails(&repo.0, "a credential the value doesn't name");
    // A whole-file entry excuses both; once the credential goes, it's stale.
    repo.write(
        mdkg_api::credentials::exceptions::FILE,
        "[[exception]]\npath = \"fixture.txt\"\npermanent = \"a test fixture\"\n",
    );
    repo.check().unwrap();
    repo.write("fixture.txt", "nothing now\n");
    let err = repo.check().expect_err("a stale exception");
    assert!(err.contains("credential gate failed"), "{err}");
    // An entry for a file the tree doesn't have is absent, not stale.
    repo.write(
        mdkg_api::credentials::exceptions::FILE,
        "[[exception]]\npath = \"not-here.txt\"\npermanent = \"exported elsewhere\"\n",
    );
    repo.check().unwrap();
}

/// The gate's recorded corpus (D2), shared with mdkg-api's detector tests.
const CORPUS: &str = include_str!("../../../mdkg-api/tests/fixtures/credentials/gate-corpus.json");

/// A corpus text's bytes: its fragments, joined. A fragment is text,
/// `{"fill": c, "n": k}` (c repeated k times) or `{"hex": "ff fe"}`.
fn joined(parts: &serde_json::Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    for part in parts.as_array().expect("fragments") {
        if let Some(text) = part.as_str() {
            bytes.extend_from_slice(text.as_bytes());
        } else if let Some(hex) = part["hex"].as_str() {
            bytes.extend(
                hex.split_whitespace()
                    .map(|b| u8::from_str_radix(b, 16).expect("a hex byte")),
            );
        } else {
            let fill = part["fill"].as_str().expect("a fill");
            let n = usize::try_from(part["n"].as_u64().expect("a fill count")).unwrap();
            bytes.extend(fill.repeat(n).into_bytes());
        }
    }
    bytes
}

/// A case's `exceptions` as the list's TOML, each row permanent.
fn corpus_list(rows: &serde_json::Value) -> String {
    let mut text = String::new();
    for row in rows.as_array().into_iter().flatten() {
        text += &format!("[[exception]]\npath = {}\n", row["path"]);
        if let Some(parts) = row.get("value") {
            text += &format!("value = {parts}\n");
        }
        text += "permanent = \"a corpus case\"\n\n";
    }
    text
}

/// Writes `files` (path to fragments) under `top`.
fn write_all(top: &Path, files: &serde_json::Value) {
    for (path, text) in files.as_object().into_iter().flatten() {
        let path = top.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, joined(text)).unwrap();
    }
}

/// Puts a link (to its fragments, joined), a FIFO or a folder at `path`,
/// removing what was there.
fn put(path: &Path, what: &serde_json::Value) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    match (what.as_str(), what.get("link")) {
        (_, Some(target)) => {
            let target = String::from_utf8(joined(target)).expect("a UTF-8 link");
            std::os::unix::fs::symlink(target, path).unwrap();
        }
        (Some("folder"), _) => std::fs::create_dir(path).unwrap(),
        (Some("fifo"), _) => {
            // macOS has no mkfifo in rustix; a test may run the tool.
            let made = Command::new("mkfifo")
                .arg(path)
                .status()
                .expect("run mkfifo");
            assert!(made.success(), "mkfifo {}", path.display());
        }
        _ => panic!("unknown replacement {what}"),
    }
}

/// D2 and F2: every case of the recorded corpus, on a checkout made with
/// git, gives exactly its recorded problems, or a refusal holding its
/// recorded text before anything is scanned: a linked `guard` folder or
/// parent, an exception list that is a link or a FIFO, and a tracked path
/// through a link or replaced by a special file are refused; the detector
/// cases hold end to end.
#[test]
fn the_recorded_corpus_holds_on_checkouts() {
    let corpus: serde_json::Value = serde_json::from_str(CORPUS).expect("corpus JSON");
    assert_eq!(corpus["version"], 1);
    let list_file = mdkg_api::credentials::exceptions::FILE;
    let stale = format!("{list_file}: a stale exception, which excuses nothing: ");
    let cases = corpus["cases"].as_array().expect("cases");
    assert!(cases.len() >= 24, "{} cases", cases.len());
    let mut wrong = Vec::new();
    for (n, case) in cases.iter().enumerate() {
        let routed = case.get("runs").and_then(serde_json::Value::as_array);
        if routed.is_some_and(|runs| !runs.iter().any(|r| r == "checkout")) {
            continue;
        }
        let name = case["name"].as_str().expect("a name");
        let repo = Repo::new(&format!("corpus-{n}"));
        if case.get("exceptions").is_some() {
            repo.write(list_file, &corpus_list(&case["exceptions"]));
        }
        if let Some(list) = case.get("list") {
            repo.write_bytes(list_file, &joined(list));
        }
        write_all(&repo.0, &case["files"]);
        repo.git(&["add", "."]);
        write_all(&repo.0.parent().unwrap().join("outside"), &case["outside"]);
        for (path, what) in case["replace"].as_object().into_iter().flatten() {
            put(&repo.0.join(path), what);
        }
        mdkg_git::fresh_reads();
        let expect = &case["expect"];
        let limits = mdkg_api::credentials::tree::Limits::DEFAULT;
        match (
            super::problems(&repo.0, &limits),
            expect["refused"].as_str(),
        ) {
            (Err(err), Some(want)) => {
                if !err.contains(want) {
                    wrong.push(format!("{name}: refused: {err}"));
                }
            }
            (Ok((problems, _)), None) => {
                let mut problems: Vec<String> = problems
                    .into_iter()
                    .map(|p| match p.strip_prefix(&stale) {
                        Some(row) => format!("stale {row}"),
                        None => p,
                    })
                    .collect();
                problems.sort();
                let want: Vec<&str> = expect["problems"]
                    .as_array()
                    .expect("problems")
                    .iter()
                    .map(|p| p.as_str().expect("a problem"))
                    .collect();
                if problems != want {
                    wrong.push(format!("{name}: {problems:?}"));
                }
            }
            (got, _) => wrong.push(format!("{name}: {got:?}")),
        }
    }
    assert!(
        wrong.is_empty(),
        "cases that don't hold:\n{}",
        wrong.join("\n")
    );
}
