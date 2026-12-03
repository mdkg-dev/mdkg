//! The affected oracle (AFFWITHDRAW, task-01a211ad-5b61): the selection
//! `check --affected` makes on a fixture change ([`mdkg_xtask::check::plan`],
//! the call `check` makes), recorded once as a golden from the spawned
//! planner of the base build e61c85ce4 (its `mdkg affected --targets
//! --base <base> --json`) before that command was withdrawn.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mdkg_xtask::affected::Plan;
use serde_json::Value;

fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    let out = cmd
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "init.templateDir="])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(dir: &Path, path: &str, text: &str) {
    let file = dir.join(path);
    fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    fs::write(file, text).expect("write");
}

/// The fixture: a three-crate workspace with target rules, and a topic
/// branch changing a library, an integration test and a document. Returns
/// the base commit.
fn oracle_fixture(dir: &Path) -> String {
    test_git::init(dir, "main");
    write(
        dir,
        ".mdkg/config.json",
        &serde_json::json!({
            "tool": "mdkg", "schema_version": 3, "format_version": "0.7",
            "graph_id": "01900000-0000-7000-8000-000000000001",
            "affected": {"version": 1, "rules": [
                {"paths": ["crates/core/src/**"], "select": {"rust_targets": [
                    {"package": "core-fx", "lib": true},
                    {"package": "cli-fx", "test": "smoke"}
                ]}},
                {"paths": ["crates/cli/tests/**"], "select": {"rust_targets": [
                    {"package": "cli-fx", "test": "smoke"}
                ]}},
                {"paths": ["docs/**"], "select": {"suites": ["platform"]}}
            ]}
        })
        .to_string(),
    );
    write(
        dir,
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
    );
    write(
        dir,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(dir, "crates/core/src/lib.rs", "pub fn f() -> u8 { 1 }\n");
    write(
        dir,
        "crates/cli/Cargo.toml",
        "[package]\nname = \"cli-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\ncore-fx = { path = \"../core\" }\n",
    );
    write(
        dir,
        "crates/cli/src/lib.rs",
        "pub fn g() -> u8 { core_fx::f() }\n",
    );
    write(
        dir,
        "crates/cli/tests/smoke.rs",
        "#[test] fn works() { assert_eq!(cli_fx::g(), 1); }\n",
    );
    write(
        dir,
        "crates/lone/Cargo.toml",
        "[package]\nname = \"lone-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(dir, "crates/lone/src/lib.rs", "\n");
    write(dir, "docs/guide.md", "# Guide\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "base"]);
    let base = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["checkout", "-q", "-b", "topic"]);
    write(dir, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    write(
        dir,
        "crates/cli/tests/smoke.rs",
        "#[test] fn works() { assert_eq!(cli_fx::g(), 2); }\n",
    );
    write(dir, "docs/guide.md", "# Guide\n\nMore.\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "topic change"]);
    base
}

/// A fresh folder under the temporary one, removed afterwards.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

fn scratch(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("mdkg-xtask-oracle-{name}-{}", std::process::id()));
    fs::create_dir(&dir).expect("reserve the fixture folder");
    Scratch(fs::canonicalize(dir).expect("canonical"))
}

/// What `check --affected <base>` plans at the fixture's head, in this
/// process, with `path` as the caller's PATH: the planner's answer with
/// its commits blanked as the golden has them, and the checked plan's
/// cargo commands.
fn planned(dir: &Path, base: &str, path: &OsStr) -> (Value, Vec<Vec<String>>) {
    let affected = mdkg_xtask::check::plan(dir, path, base, None)
        .unwrap_or_else(|e| panic!("check's plan: {e:?}"));
    let Plan::Selective(selection) = affected.plan else {
        panic!("not a selective plan")
    };
    let mut commands = vec![selection.clippy().expect("clippy")];
    commands.extend(selection.build());
    commands.extend(selection.tests(None));
    let mut answer = serde_json::to_value(&affected.answer).expect("the answer");
    answer["base"] = serde_json::json!({"rev": "<base>", "sha": "<base>"});
    answer["head"]["sha"] = Value::from("<head>");
    (answer, commands)
}

fn golden() -> Value {
    serde_json::from_str(include_str!("golden/affected-oracle.json")).expect("the golden")
}

/// The cargo commands the spawned plan became.
fn spawned_commands() -> Vec<Vec<String>> {
    let words = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
    let mut nextest = words("nextest run -p cli-fx -p core-fx -E");
    nextest.push("binary_id(=cli-fx::smoke) or (package(=core-fx) & kind(lib))".into());
    nextest.push("--no-tests=pass".into());
    vec![
        words("clippy -p cli-fx -p core-fx --all-targets --quiet -- -D warnings"),
        words("nextest run -p cli-fx -p core-fx --no-run"),
        nextest,
    ]
}

/// The request [`oracle_child`] reads: the fixture's folder and base.
const CHILD: &str = "MDKG_XTASK_ORACLE_CHILD";

/// Writes, in `bin`, a program for each of `names` that leaves the mark
/// `bin/started` and fails: a sentinel for a program that must not run.
#[cfg(unix)]
fn sentinels(bin: &Path, names: &[&str]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(bin).expect("the sentinels' folder");
    let mark = bin.join("started");
    for name in names {
        let program = bin.join(name);
        fs::write(
            &program,
            format!("#!/bin/sh\n: > '{}'\nexit 1\n", mark.display()),
        )
        .expect("sentinel");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("sentinel");
    }
    mark
}

/// [`oracle_child`] for the fixture at `dir`, with the launcher's and Git's
/// variables cleared (they would pin another checkout's trust) and
/// `MDKG_BIN` unset; or, given `planted`, with two folders of sentinels on
/// the front of `PATH`: one outside the checkout holding `mdkg` and
/// `mdkg-next` (also named by `MDKG_BIN`), one inside it holding `git`,
/// `cargo` and `go`, as a change could plant them. Neither may start.
fn plan_in_child(dir: &Path, base: &str, planted: Option<&Path>) {
    let mut child = Command::new(std::env::current_exe().expect("this test program"));
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        if name.starts_with("GIT_") || name.starts_with("MDKG_") || name == "TRACEPARENT" {
            child.env_remove(name);
        }
    }
    child
        .args(["--ignored", "--exact", "oracle_child", "--nocapture"])
        .env(CHILD, format!("{}\n{base}", dir.display()));
    let mut marks = Vec::new();
    #[cfg(unix)]
    if let Some(outside) = planted {
        let inside = dir.join("tools");
        marks.push(sentinels(outside, &["mdkg", "mdkg-next"]));
        marks.push(sentinels(&inside, &["git", "cargo", "go"]));
        let path = std::env::join_paths([outside.to_path_buf(), inside].into_iter().chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .expect("PATH");
        child
            .env("PATH", path)
            .env("MDKG_BIN", outside.join("mdkg"));
    }
    #[cfg(not(unix))]
    let _ = planted;
    let out = child.output().expect("run the child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "planted={planted:?}:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for mark in marks {
        assert!(!mark.exists(), "a sentinel was started: {}", mark.display());
    }
}

/// [`plan_in_child`]'s child: plans the fixture as `check` does, in this
/// process, and checks the answer against the golden and the commands
/// against the spawned plan's. Run without its request, it fails.
#[test]
#[ignore = "plan_in_child's child; not a check of its own"]
fn oracle_child() {
    let request = std::env::var_os(CHILD)
        .expect("run only as plan_in_child's child, which sets MDKG_XTASK_ORACLE_CHILD");
    let request = request.to_string_lossy().into_owned();
    let (dir, base) = request.split_once('\n').expect("folder and base");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let (answer, commands) = planned(Path::new(dir), base, &path);
    assert_eq!(answer, golden());
    assert_eq!(commands, spawned_commands());
}

/// The in-process selection equals the spawned planner's golden, and
/// becomes the cargo commands the spawned plan became, with `MDKG_BIN`
/// unset.
#[test]
fn the_in_process_plan_matches_the_spawned_planners_golden() {
    let s = scratch("match");
    let base = oracle_fixture(&s.0);
    plan_in_child(&s.0, &base, None);
}

/// `check --affected` plans with no mdkg executable, and with no program
/// planted in the checkout: with `MDKG_BIN` and the first `mdkg` on `PATH`
/// naming programs outside the checkout that leave a mark when started,
/// and the first `git`, `cargo` and `go` on it in a folder inside the
/// checkout, the selection is still the golden's and nothing is marked.
#[cfg(unix)]
#[test]
fn no_mdkg_executable_or_planted_tool_is_started() {
    let s = scratch("no-bin");
    let base = oracle_fixture(&s.0);
    let bin = scratch("sentinels");
    plan_in_child(&s.0, &base, Some(&bin.0));
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
