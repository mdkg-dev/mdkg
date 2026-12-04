//! `mdkg --version` and `version --json` name the commit the binary
//! was built from, so a reinstall can confirm what it installed.

use std::process::Command;

use serde_json::Value;

mod common;

#[path = "../build.rs"]
mod build_script;

/// The commit build.rs recorded for this build: the binary under test was
/// compiled from the same run, so it must report this one. Live HEAD can
/// move after the build (a commit while `xtask check` runs).
const BUILT_FROM: &str = env!("MDKG_BUILD_COMMIT");

#[test]
#[ignore = "run by the build provenance regression with a fixture HOME"]
fn build_script_fixture() {
    build_script::main();
}

#[test]
fn build_provenance_survives_a_malformed_home_gitconfig() {
    let home = common::temp::dir("version-home");
    std::fs::write(home.join(".gitconfig"), "[malformed\n").expect("fixture config");
    let global = home.join("check.gitconfig");
    std::fs::write(&global, "[init]\n\tdefaultBranch = main\n").expect("check config");
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--ignored",
            "--exact",
            "build_script_fixture",
            "--nocapture",
        ])
        .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_GLOBAL", global)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("run build script fixture");
    std::fs::remove_dir_all(home).expect("remove fixture");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).expect("build output");
    let commit = stdout
        .lines()
        .find_map(|line| line.strip_prefix("cargo:rustc-env=MDKG_BUILD_COMMIT="))
        .expect("build commit");
    assert!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "a full build commit id: {commit}"
    );
}

/// Whether `commit` is the checkout's HEAD or an ancestor of it. Git
/// failing (no checkout, no such object) panics, saying so. No `GIT_*`
/// variable (a hook's `GIT_DIR`) points it at another repository.
fn reaches_head(commit: &str) -> bool {
    let mut git = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            git.env_remove(key);
        }
    }
    let status = git
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(env!("CARGO_MANIFEST_DIR"))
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
