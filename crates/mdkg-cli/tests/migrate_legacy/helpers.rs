//! The scratch repositories and the `mdkg` and git runs the tests share.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::common;

pub(crate) struct Scratch(pub(crate) common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

pub(crate) fn scratch() -> Scratch {
    let dir = common::temp::dir("mdkg-cli-migrate-legacy");
    Scratch(dir.canonical())
}

pub(crate) fn copy_tree(src: &Path, dest: &Path) {
    for entry in fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let target = dest.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            fs::create_dir_all(&target).expect("mkdir");
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

pub(crate) fn isolated(cmd: &mut Command) -> &mut Command {
    common::without_launcher_env(cmd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-10-24T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-10-24T12:00:00Z")
        .env_remove("MDKG_MIGRATE_CRASH_AFTER")
}

pub(crate) fn git(repo: &Path, args: &[&str]) -> String {
    let out = isolated(Command::new("git").arg("-C").arg(repo).args(args))
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(crate) fn mdkg(repo: &Path, args: &[&str]) -> std::process::Output {
    mdkg_env(repo, args, &[])
}

/// `mdkg` with `env` set, such as a crash point.
pub(crate) fn mdkg_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut cmd)
        .arg("--root")
        .arg(repo)
        .args(["--as", "a-worker"])
        .args(args)
        .env("MDKG_NOW_MS", "1000")
        .envs(env.iter().copied());
    cmd.output().expect("run mdkg")
}

pub(crate) fn run(repo: &Path, args: &[&str]) -> (i32, Value) {
    let mut all = args.to_vec();
    all.push("--json");
    let out = mdkg(repo, &all);
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "{args:?}: no JSON: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    common::conforms_envelope(&envelope);
    (out.status.code().unwrap_or(-1), envelope)
}

pub(crate) fn codes(envelope: &Value) -> Vec<String> {
    envelope["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["code"].as_str().map(str::to_string))
        .collect()
}

/// Every file in the repository but git's own and the ignored index.
pub(crate) fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .expect("rel")
                .to_string_lossy()
                .into_owned();
            if rel == ".git" || rel.starts_with(".mdkg/index") {
                continue;
            }
            if entry.file_type().expect("type").is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(rel, fs::read(&path).expect("read"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

pub(crate) fn dry_run(repo: &Path, extra: &[&str]) -> String {
    let mut args = vec!["migrate", "--dry-run"];
    args.extend_from_slice(extra);
    let (code, out) = run(repo, &args);
    assert_eq!(code, 0, "{out}");
    out["data"]["plan"].as_str().expect("plan").to_string()
}

pub(crate) fn apply(repo: &Path, extra: &[&str]) -> Value {
    let hash = dry_run(repo, extra);
    let mut args = vec!["migrate", "--apply", &hash];
    args.extend_from_slice(extra);
    let (code, out) = run(repo, &args);
    assert_eq!(code, 0, "{out}");
    out
}

pub(crate) fn id_of(text: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix("id: "))
        .expect("id")
        .to_string()
}

pub(crate) fn field<'a>(text: &'a str, key: &str) -> &'a str {
    let prefix = format!("{key}: ");
    text.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no {key} in {text}"))
}

/// `show <handle>`'s id, or the failing envelope.
pub(crate) fn shown(repo: &Path, handle: &str) -> Result<String, (i32, Value)> {
    let (code, out) = run(repo, &["show", handle, "--fields", "id"]);
    match out["data"]["node"]["id"].as_str() {
        Some(id) if code == 0 => Ok(id.to_string()),
        _ => Err((code, out)),
    }
}

/// Commits what's staged, as the fixture's author (`isolated`).
pub(crate) fn commit(repo: &Path, message: &str) {
    git(repo, &["commit", "-q", "-m", message]);
}

/// The first diagnostic's message.
pub(crate) fn message(envelope: &Value) -> &str {
    envelope["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default()
}
