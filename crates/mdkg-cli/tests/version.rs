//! `mdkg --version` and `version --json` name the commit the binary
//! was built from, so a reinstall can confirm what it installed.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

mod common;

#[path = "../build.rs"]
mod build_script;

/// The commit build.rs recorded for this build: the binary under test was
/// compiled from the same run, so it must report this one. Live HEAD can
/// move after the build (a commit while `xtask check` runs).
const BUILT_FROM: &str = env!("MDKG_BUILD_COMMIT");

#[test]
#[ignore = "run in a subprocess by the build provenance regressions"]
fn build_script_fixture() {
    build_script::main();
}

fn run_build_script(dir: &Path, configure: impl FnOnce(&mut Command)) -> String {
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--ignored",
            "--exact",
            "build_script_fixture",
            "--nocapture",
        ])
        .env("CARGO_MANIFEST_DIR", dir)
        .env("CARGO_PKG_VERSION", env!("CARGO_PKG_VERSION"))
        .current_dir(dir);
    configure(&mut command);
    let output = command.output().expect("run build script fixture");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).expect("build output")
}

fn assert_build_stamp(stdout: &str, commit: &str, dirty: &str) {
    for (name, value) in [("COMMIT", commit), ("DIRTY", dirty)] {
        let directive = format!("cargo:rustc-env=MDKG_BUILD_{name}={value}");
        assert!(stdout.lines().any(|line| line == directive), "{stdout}");
    }
}

fn fixture_git(repo: &Path, args: &[&str]) -> String {
    let output = build_script::git_command(repo, repo, None)
        .expect("git command")
        .args(args)
        .stderr(Stdio::piped())
        .output()
        .expect("fixture git");
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout)
        .expect("git output")
        .trim()
        .into()
}

fn init_fixture_workspace(repo: &Path) -> String {
    let dir = repo.join("crates/mdkg-cli");
    fs::create_dir_all(&dir).expect("create fixture workspace");
    fixture_git(repo, &["init", "--quiet", "--template="]);
    fixture_git(repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    fs::write(repo.join("Cargo.toml"), "[workspace]\n").expect("fixture manifest");
    fixture_git(repo, &["add", "Cargo.toml"]);
    let tree = fixture_git(repo, &["write-tree"]);
    let commit = fixture_git(
        repo,
        &[
            "-c",
            "user.name=Version Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            &tree,
            "-m",
            "fixture workspace",
        ],
    );
    fixture_git(repo, &["update-ref", "HEAD", &commit]);
    commit
}

fn emit_to_string(dir: &Path, configure: impl FnMut(&mut Command)) -> String {
    let mut out = Vec::new();
    build_script::emit(dir, env!("CARGO_PKG_VERSION"), configure, &mut out);
    String::from_utf8(out).expect("utf-8 build directives")
}

#[test]
fn build_git_command_keeps_its_hardening_and_scopes_the_directory() {
    let workspace = Path::new(OsStr::from_bytes(b"/fixture/checkout \xff"));
    let dir = workspace.join("crates/mdkg-cli");
    let mut safe_directory = OsString::from("safe.directory=");
    safe_directory.push(workspace);
    let command =
        build_script::git_command(&dir, workspace, Some("empty-tree")).expect("git command");
    let mut expected = [
        "--no-replace-objects",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.commitGraph=false",
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
    ]
    .map(OsStr::new)
    .to_vec();
    expected.extend([
        safe_directory.as_os_str(),
        OsStr::new("--attr-source=empty-tree"),
    ]);
    expected.extend([OsStr::new("-C"), dir.as_os_str()]);
    assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
    for (name, value) in [
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_GRAFT_FILE", "/dev/null/none"),
        ("GIT_SHALLOW_FILE", "/dev/null/none"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_ALLOW_PROTOCOL", "none"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_ATTR_NOSYSTEM", "1"),
    ] {
        let actual = command.get_envs().find(|(key, _)| *key == name);
        assert_eq!(actual, Some((OsStr::new(name), Some(OsStr::new(value)))));
    }
    assert!(build_script::git_command(&dir, Path::new("/fixture/*"), None).is_none());
    assert!(build_script::git_command(&dir, Path::new("*"), None).is_none());
    assert!(build_script::git_command(&dir, Path::new("relative/workspace"), None).is_none());
}

#[test]
fn build_git_trusts_the_workspace_with_different_ownership() {
    let root = common::temp::dir("version-safe-dir").canonical();
    let repo = root.join("wheel checkout");
    let commit = init_fixture_workspace(&repo);
    let dir = repo.join("crates/mdkg-cli");
    let discover = |allowed: &Path| {
        build_script::git_command(&dir, allowed, None)
            .expect("git command")
            // Git's own test switch forces the ownership check without chown.
            .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
            .env("LC_ALL", "C")
            .args(["rev-parse", "--show-toplevel"])
            .stderr(Stdio::piped())
            .output()
            .expect("discover repo")
    };
    let rejected = discover(&root);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("dubious ownership"));
    let accepted = discover(&repo);
    assert!(accepted.status.success(), "{accepted:?}");
    assert_eq!(
        String::from_utf8_lossy(&accepted.stdout).trim_end(),
        repo.to_str().expect("fixture path")
    );

    let foreign_owner = |command: &mut Command| {
        command.env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
    };
    let clean_repo =
        build_script::where_git_is_with(&dir, foreign_owner).expect("clean repo under foreign uid");
    assert_eq!(clean_repo.top.canonicalize().expect("top"), repo);
    assert_eq!(clean_repo.commit.as_deref(), Some(commit.as_str()));
    assert_eq!(clean_repo.head_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(clean_repo.dirty, Some(false));
    let clean_stamp = emit_to_string(&dir, foreign_owner);
    assert_build_stamp(&clean_stamp, &commit, "false");
    assert!(
        clean_stamp.contains(&format!(
            "cargo:rustc-env=MDKG_BUILD_VERSION={} (commit {commit}, built ",
            env!("CARGO_PKG_VERSION")
        )),
        "{clean_stamp}"
    );

    fs::write(repo.join("Cargo.toml"), "[workspace]\n# dirty\n").expect("dirty fixture manifest");
    let dirty_repo =
        build_script::where_git_is_with(&dir, foreign_owner).expect("dirty repo under foreign uid");
    assert_eq!(dirty_repo.commit.as_deref(), Some(commit.as_str()));
    assert_eq!(dirty_repo.dirty, Some(true));
    let dirty_stamp = emit_to_string(&dir, foreign_owner);
    assert_build_stamp(&dirty_stamp, &commit, "true");
    assert!(
        dirty_stamp.contains(&format!(
            "cargo:rustc-env=MDKG_BUILD_VERSION={} (commit {commit}, dirty, built ",
            env!("CARGO_PKG_VERSION")
        )),
        "{dirty_stamp}"
    );
    root.cleanup();
}

#[test]
fn build_provenance_handles_newline_and_non_utf8_workspace_paths() {
    let root = common::temp::dir("version-weird-paths").canonical();
    let check_workspace = |workspace: &Path| {
        let commit = init_fixture_workspace(workspace);
        let dir = workspace.join("crates/mdkg-cli");
        let clean = build_script::where_git_is_with(&dir, |_| {}).expect("clean weird-path repo");
        assert_eq!(clean.top.canonicalize().expect("top"), workspace);
        assert_eq!(clean.commit.as_deref(), Some(commit.as_str()));
        assert_eq!(clean.head_ref.as_deref(), Some("refs/heads/main"));
        assert_eq!(clean.dirty, Some(false));
        assert_build_stamp(&emit_to_string(&dir, |_| {}), &commit, "false");

        fs::write(workspace.join("Cargo.toml"), "[workspace]\n# dirty\n")
            .expect("dirty weird-path manifest");
        let dirty = build_script::where_git_is_with(&dir, |_| {}).expect("dirty weird-path repo");
        assert_eq!(dirty.commit.as_deref(), Some(commit.as_str()));
        assert_eq!(dirty.dirty, Some(true));
        assert_build_stamp(&emit_to_string(&dir, |_| {}), &commit, "true");
    };

    check_workspace(&root.join("checkout\nline2"));
    #[cfg(target_os = "linux")]
    check_workspace(&root.join(OsStr::from_bytes(b"checkout-\xff")));
    root.cleanup();
}

#[test]
fn build_provenance_survives_untrusted_git_config() {
    let root = common::temp::dir("version-config").canonical();
    let repo = root.join("repo");
    let commit = init_fixture_workspace(&repo);
    let dir = repo.join("crates/mdkg-cli");

    fixture_git(
        &repo,
        &[
            "config",
            "--local",
            "core.fsmonitor",
            ": > fsmonitor-ran; #",
        ],
    );
    fixture_git(
        &repo,
        &["config", "--local", "core.hooksPath", ".git/build-hooks"],
    );
    let hooks = repo.join(".git/build-hooks");
    fs::create_dir(&hooks).expect("fixture hook dir");
    let hook = hooks.join("post-index-change");
    fs::write(&hook, "#!/bin/sh\n: > \"$1\"\n").expect("fixture hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod fixture hook");

    // Hardened git_command overrides core.hooksPath=/dev/null, so running the
    // hook without --ignore-missing fails and leaves no sentinel.
    let suppressed = build_script::git_command(&repo, &repo, None)
        .expect("git command")
        .args(["hook", "run", "post-index-change", "--", "hook-ran"])
        .output()
        .expect("suppressed hook run");
    assert!(!suppressed.status.success(), "{suppressed:?}");
    assert!(!repo.join("hook-ran").exists());

    // Positive control: without core.hooksPath=/dev/null, the repo-local
    // core.hooksPath fires the hook and creates the sentinel.
    let git_bin = build_script::git_command(&repo, &repo, None)
        .expect("git command")
        .get_program()
        .to_os_string();
    let mut safe_directory = OsString::from("safe.directory=");
    safe_directory.push(&repo);
    let positive = Command::new(&git_bin)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-c")
        .arg(&safe_directory)
        .arg("-C")
        .arg(&repo)
        .args(["hook", "run", "post-index-change", "--", "hook-ran"])
        .output()
        .expect("positive hook run");
    assert!(positive.status.success(), "{positive:?}");
    assert!(repo.join("hook-ran").exists());
    fs::remove_file(repo.join("hook-ran")).expect("remove hook sentinel");

    for file in [".gitconfig", "global.gitconfig", "system.gitconfig"] {
        fs::write(root.join(file), "[malformed\n").expect("fixture config");
    }
    let configure = |command: &mut Command| {
        command
            .env("HOME", &*root)
            .env("XDG_CONFIG_HOME", root.join(".config"))
            .env("GIT_CONFIG_GLOBAL", root.join("global.gitconfig"))
            .env("GIT_CONFIG_SYSTEM", root.join("system.gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "0");
    };
    let linked = root.join("linked checkout");
    symlink(&repo, &linked).expect("symlink to fixture workspace");
    let stdout = run_build_script(&linked.join("crates/mdkg-cli"), configure);
    assert_build_stamp(&stdout, &commit, "false");
    assert!(!repo.join("fsmonitor-ran").exists());
    assert!(!repo.join("hook-ran").exists());

    // Prove the configured monitor would run during status without the override.
    fixture_git(
        &repo,
        &[
            "-c",
            "core.fsmonitor=: > fsmonitor-ran; #",
            "status",
            "--porcelain",
        ],
    );
    assert!(repo.join("fsmonitor-ran").exists());

    fs::write(repo.join(".git/config"), "[malformed\n").expect("malformed repo config");
    let stdout = run_build_script(&dir, configure);
    assert_build_stamp(&stdout, "unknown", "unknown");
    root.cleanup();
}

#[test]
fn build_provenance_falls_back_outside_git() {
    let root = common::temp::dir("version-no-git");
    let dir = root.join("crates/mdkg-cli");
    fs::create_dir_all(&dir).expect("create crate dir");
    assert_build_stamp(&run_build_script(&dir, |_| {}), "unknown", "unknown");

    let commit = "abcd0123456789abcdef0123456789abcdef0123";
    let vcs = dir.join(".cargo_vcs_info.json");
    fs::write(&vcs, format!(r#"{{"git":{{"sha1":"{commit}"}}}}"#)).expect("fixture VCS info");
    assert_build_stamp(&run_build_script(&dir, |_| {}), commit, "false");
    fs::write(
        &vcs,
        format!(r#"{{"git":{{"sha1":"{commit}","dirty":true}}}}"#),
    )
    .expect("fixture dirty VCS info");
    assert_build_stamp(&run_build_script(&dir, |_| {}), commit, "true");
    root.cleanup();
}

#[test]
fn build_provenance_ignores_unrelated_enclosing_repo() {
    let root = common::temp::dir("version-unrelated-repo").canonical();
    let other_repo = root.join("other-repo");
    let other_commit = init_fixture_workspace(&other_repo);
    let pkg = other_repo.join("vendor/mdkg-0.7.7");
    fs::create_dir_all(&pkg).expect("create flat package dir");

    // Layout check rejects non-`crates/mdkg-cli` paths before spawning git.
    let discovered = build_script::where_git_is_with(&pkg, |_| {
        panic!("git must not be invoked outside crates/mdkg-cli")
    });
    assert!(discovered.is_none());
    assert_build_stamp(&run_build_script(&pkg, |_| {}), "unknown", "unknown");

    let pkg_commit = "abcd0123456789abcdef0123456789abcdef0123";
    assert_ne!(pkg_commit, other_commit);
    let vcs = pkg.join(".cargo_vcs_info.json");
    fs::write(&vcs, format!(r#"{{"git":{{"sha1":"{pkg_commit}"}}}}"#)).expect("fixture VCS info");
    assert_build_stamp(&run_build_script(&pkg, |_| {}), pkg_commit, "false");
    fs::write(
        &vcs,
        format!(r#"{{"git":{{"sha1":"{pkg_commit}","dirty":true}}}}"#),
    )
    .expect("fixture dirty VCS info");
    assert_build_stamp(&run_build_script(&pkg, |_| {}), pkg_commit, "true");
    root.cleanup();
}

/// Whether `commit` is the checkout's HEAD or an ancestor of it. Git
/// failing (no checkout, no such object) panics, saying so. No `GIT_*`
/// variable (a hook's `GIT_DIR`) points it at another repository.
fn reaches_head(commit: &str) -> bool {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = dir.join("../..").canonicalize().expect("workspace");
    let status = build_script::git_command(dir, &workspace, None)
        .expect("git command")
        .stderr(Stdio::inherit())
        .args(["merge-base", "--is-ancestor", commit, "HEAD"])
        .status()
        .expect("git runs");
    match status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => panic!("git merge-base failed ({status}) for {commit}"),
    }
}

#[test]
fn version_names_the_commit_it_was_built_from() {
    let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .args(["version", "--json"])
        .output()
        .expect("run mdkg");
    assert!(out.status.success());
    let envelope: Value = serde_json::from_slice(&out.stdout).expect("json");
    common::conforms("version", &envelope);
    let data = &envelope["data"];
    assert!(
        matches!(BUILT_FROM.len(), 40 | 64) && BUILT_FROM.bytes().all(|b| b.is_ascii_hexdigit()),
        "a full commit id: {BUILT_FROM}"
    );
    assert_eq!(data["commit"], BUILT_FROM, "{envelope}");
    assert!(
        reaches_head(BUILT_FROM),
        "{BUILT_FROM} is HEAD or behind it"
    );
    assert_eq!(data["version"], env!("CARGO_PKG_VERSION"));
    assert!(data["dirty"].is_boolean(), "{envelope}");
    assert_eq!(data["lease_authority"], 1);
    let built = data["built"].as_str().expect("built");
    assert!(built.len() == 20 && built.ends_with('Z'), "{built}");

    let line = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--version")
        .output()
        .expect("run mdkg");
    assert!(line.status.success());
    let text = String::from_utf8(line.stdout).expect("utf-8");
    assert!(
        text.starts_with(&format!(
            "mdkg {} (commit {BUILT_FROM}",
            env!("CARGO_PKG_VERSION")
        )),
        "{text}"
    );
    // The line says "no FIDO2" exactly when mdkg-presence, as Cargo
    // resolved its features for this build, has no backend
    // (`mdkg_presence::fido2::BACKEND`, set by the backend module that
    // compiled). `xtask check` also runs this test with `mdkg-serve/fido2` on
    // and the CLI's `fido2` off, and with no FIDO2 at all.
    assert_eq!(
        text.contains("; no FIDO2 in this build: "),
        !mdkg_serve::FIDO2,
        "{text}"
    );
    // The plain command says the same, and needs no graph.
    let plain = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("version")
        .current_dir(std::env::temp_dir())
        .output()
        .expect("run mdkg");
    assert!(plain.status.success());
    assert_eq!(String::from_utf8(plain.stdout).expect("utf-8"), text);
}

#[test]
fn version_advertises_shipped_capabilities() {
    let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .args(["version", "--json"])
        .output()
        .expect("run mdkg");
    assert!(out.status.success());
    let envelope: Value = serde_json::from_slice(&out.stdout).expect("json");
    // A17's public capability list keeps old names and excludes draft surfaces.
    assert_eq!(
        envelope["data"]["capabilities"],
        serde_json::json!([
            "agents.delivery.digest",
            "agents.status.reattach",
            "agents.stop.drain",
            "channels",
            "events",
            "events.agents",
            "git.serve",
            "ledger",
            "machine.show",
            "msg.relay_in",
            "msg.watch",
            "node.extensions",
            "refs.foreign",
            "run.wrapper",
            "serve.local",
            "turn.output"
        ])
    );
}
