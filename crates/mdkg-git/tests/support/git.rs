//! Git setup shared by the workspace's test fixtures.

use std::path::Path;
use std::process::{Command, Output};

/// Make a repository whose branch and identity belong to the fixture.
#[allow(dead_code)] // Targets that only need a special layout call init_with.
pub(crate) fn init(dir: &Path, branch: &str) {
    init_with(dir, branch, &[]);
}

pub(crate) fn init_with(dir: &Path, branch: &str, options: &[&str]) {
    let out = try_init_with(dir, branch, options);
    assert_success(dir, "init", &out);
}

/// Let layout probes skip a Git version that cannot create the fixture.
pub(crate) fn try_init_with(dir: &Path, branch: &str, options: &[&str]) -> Output {
    let out = init_repository(dir, branch, options);
    if out.status.success() {
        set_identity(dir);
    }
    out
}

/// Set the branch for fixtures that assert config behavior or set identity per commit.
#[allow(dead_code)] // Most targets use a repository-local identity.
pub(crate) fn init_without_identity(dir: &Path, branch: &str, options: &[&str]) {
    let out = init_repository(dir, branch, options);
    assert_success(dir, "init", &out);
}

fn init_repository(dir: &Path, branch: &str, options: &[&str]) -> Output {
    std::fs::create_dir_all(dir).expect("create fixture directory");
    git(dir)
        .args(["init", "--quiet", "--initial-branch", branch])
        .args(options)
        .output()
        .expect("run git init")
}

/// Clones take their branch from the source and need a local identity of their own.
pub(crate) fn set_identity(dir: &Path) {
    for (key, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.invalid"),
    ] {
        let out = git(dir)
            .args(["config", "--local", key, value])
            .output()
            .expect("run git config");
        assert_success(dir, "config", &out);
    }
}

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH for git"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

/// Commit using the fixture's repository-local identity.
#[allow(dead_code)] // Some targets only use repository setup.
pub(crate) fn commit(dir: &Path, args: &[&str]) {
    commit_with(dir, "commit", args);
}

/// Write a commit object using the fixture's repository-local identity.
#[allow(dead_code)] // Only plumbing fixtures need a commit object id.
pub(crate) fn commit_tree(dir: &Path, args: &[&str]) -> String {
    let out = commit_with(dir, "commit-tree", args);
    String::from_utf8(out.stdout)
        .expect("git commit object id")
        .trim()
        .to_owned()
}

fn commit_with(dir: &Path, subcommand: &str, args: &[&str]) -> Output {
    let out = git(dir)
        .args(["-c", "user.useConfigOnly=true", subcommand])
        .args(args)
        .output()
        .expect("run git commit");
    assert_success(dir, subcommand, &out);
    out
}

fn assert_success(dir: &Path, subcommand: &str, out: &Output) {
    assert!(
        out.status.success(),
        "git {subcommand} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}
