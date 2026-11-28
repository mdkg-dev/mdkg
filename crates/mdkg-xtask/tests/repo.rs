//! The checkout's own settings the runner depends on.

use std::path::{Path, PathBuf};

fn scratch(name: &str) -> Scratch {
    let root = std::env::temp_dir().join(format!("mdkg-{name}-{}", std::process::id()));
    std::fs::create_dir(&root).expect("create a scratch directory");
    Scratch(root)
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cargo_deny_refuses_an_offline_git_dependency_fixture() {
    use std::{fs, process::Command};

    let top = mdkg_xtask::checkout().unwrap();
    let root = scratch("deny-fixture");
    let cargo = |args: &[&str]| {
        Command::new("cargo")
            .args(args)
            .env_remove("CARGO_REGISTRY_TOKEN")
            .current_dir(&root.0)
            .output()
            .expect("run Cargo")
    };
    for (path, name, deps) in [
        (
            "",
            "fixture",
            "[dependencies]\nplanted = { path = \"dep\" }\n",
        ),
        ("dep", "planted", ""),
    ] {
        let package = root.0.join(path);
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(package.join("src/lib.rs"), "").unwrap();
        fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\nlicense = \"MIT\"\n{deps}"),
        )
        .unwrap();
    }
    let output = cargo(&["metadata", "--offline", "--format-version=1"]);
    assert!(output.status.success(), "{output:?}");
    let mut metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let path = root.0.join("metadata.json");
    let config = top.join("deny.toml");
    let deny = || {
        cargo(&[
            "deny",
            "--offline",
            "--locked",
            "--config",
            config.to_str().unwrap(),
            "--metadata-path",
            path.to_str().unwrap(),
            "--format",
            "json",
            "check",
            "sources",
        ])
    };
    fs::write(&path, metadata.to_string()).unwrap();
    let allowed = deny();
    assert!(allowed.status.success(), "{allowed:?}");
    // Supply the resolved metadata so the git source is checked without
    // resolving or fetching it.
    let dependency = metadata["packages"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|p| p["name"] == "planted")
        .unwrap();
    dependency["source"] = serde_json::json!(
        "git+https://fixture.invalid/planted#0000000000000000000000000000000000000001"
    );
    fs::write(&path, metadata.to_string()).unwrap();
    let refused = deny();
    assert!(!refused.status.success(), "{refused:?}");
    let diagnostics: Vec<serde_json::Value> = String::from_utf8_lossy(&refused.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["fields"]["severity"] == "error"
                && diagnostic["fields"]["code"] == "source-not-allowed"
        }),
        "{diagnostics:?}"
    );
}

#[test]
fn clippy_scope_fixture_fires_in_each_workspace_crate() {
    use std::{fs, process::Command};

    let top = mdkg_xtask::checkout().unwrap();
    let dir = scratch("clippy-scope");
    let source = clippy_fixture(&dir);
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--offline",
            "--locked",
            "--no-deps",
            "--format-version=1",
        ])
        .env_remove("CARGO_REGISTRY_TOKEN")
        .current_dir(&top)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let packages: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let policy = clippy_config(&top.join("clippy.toml"));
    let workspace: toml_edit::DocumentMut = fs::read_to_string(top.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    for package in packages["packages"].as_array().unwrap() {
        let manifest = Path::new(package["manifest_path"].as_str().unwrap());
        let member = manifest.parent().unwrap();
        let manifest: toml_edit::DocumentMut =
            fs::read_to_string(manifest).unwrap().parse().unwrap();
        let lints = &manifest["lints"];
        let clippy = if lints.get("workspace").and_then(|v| v.as_bool()) == Some(true) {
            &workspace["workspace"]["lints"]["clippy"]
        } else {
            &lints["clippy"]
        };
        assert_eq!(
            clippy.get("disallowed_methods").and_then(|v| v.as_str()),
            Some("deny"),
            "Clippy policy for {}",
            member.display()
        );
        for configs in member.ancestors().take_while(|p| *p != top) {
            for name in [".clippy.toml", "clippy.toml"] {
                let path = configs.join(name);
                if path.is_file() {
                    let local = clippy_config(&path);
                    let paths = |table: &toml_edit::Array| {
                        table
                            .iter()
                            .filter_map(|v| {
                                v.as_str()
                                    .or_else(|| v.as_inline_table()?.get("path")?.as_str())
                            })
                            .map(str::to_owned)
                            .collect::<std::collections::BTreeSet<_>>()
                    };
                    let missing = paths(&policy)
                        .difference(&paths(&local))
                        .cloned()
                        .collect::<Vec<_>>();
                    assert!(missing.is_empty(), "{} hides {missing:?}", path.display());
                }
            }
        }
        let output = clippy_driver(member, &dir, &source).output().unwrap();
        reject_methods(output, &["std::fs::File::lock", "std::fs::File::try_lock"]);
        reject_methods(
            clippy_driver(member, &dir, &source)
                .env("CLIPPY_CONF_DIR", top.join("guard/product-clippy"))
                .args(["--cfg", "product_policy"])
                .output()
                .unwrap(),
            &[
                "std::fs::File::lock",
                "std::fs::File::try_lock",
                "std::fs::File::lock_shared",
                "std::fs::File::try_lock_shared",
                "std::env::var",
                "std::env::var_os",
                "std::env::vars",
                "std::env::vars_os",
                "std::fs::read_dir",
                "std::path::Path::read_dir",
                "std::process::Command::new",
            ],
        );
    }
}

#[cfg(unix)]
#[test]
fn product_clippy_methods_reject_renames_qualified_calls_macros_and_rustix() {
    use std::{ffi::OsString, fs};

    let top = mdkg_xtask::checkout().unwrap();
    let dir = scratch("clippy-product");
    let source = clippy_fixture(&dir);
    let exe = std::env::current_exe().unwrap();
    let deps = exe.parent().unwrap();
    let mut library = fs::read_dir(deps)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("librustix-") && name.ends_with(".rlib"))
        })
        .collect::<Vec<_>>();
    library.sort();
    assert!(!library.is_empty(), "xtask's rustix library");
    let mut search = OsString::from("dependency=");
    search.push(deps);
    let expected = [
        "std::fs::File::lock",
        "std::fs::File::try_lock",
        "std::env::var",
        "std::env::var_os",
        "std::env::vars",
        "std::env::vars_os",
        "std::fs::read_dir",
        "std::path::Path::read_dir",
        "rustix::fs::Dir::read_from",
        "std::fs::File::lock_shared",
        "std::fs::File::try_lock_shared",
        "std::process::Command::new",
    ];
    let mut failed = Vec::new();
    for path in library {
        let mut rustix = OsString::from("rustix=");
        rustix.push(path);
        let output = clippy_driver(&top, &dir, &source)
            .env("CLIPPY_CONF_DIR", top.join("guard/product-clippy"))
            .args(["--cfg", "product_policy", "--cfg", "rustix_policy", "-L"])
            .arg(&search)
            .arg("--extern")
            .arg(rustix)
            .output()
            .unwrap();
        if lint_errors(&output).is_ok_and(|actual| methods_match(&actual, &expected)) {
            return;
        }
        failed.push(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    panic!("product Clippy fixture did not reject every method: {failed:?}");
}

fn clippy_fixture(dir: &Scratch) -> PathBuf {
    let source = dir.0.join("fixture.rs");
    std::fs::write(&source, include_str!("fixtures/deterministic_methods.rs"))
        .expect("write Clippy fixture");
    source
}

fn clippy_config(path: &Path) -> toml_edit::Array {
    let doc: toml_edit::DocumentMut = std::fs::read_to_string(path)
        .expect("read Clippy config")
        .parse()
        .expect("parse Clippy config");
    doc.get("disallowed-methods")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

fn clippy_driver(member: &Path, dir: &Scratch, source: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("clippy-driver");
    cmd.current_dir(member)
        .env("CARGO_MANIFEST_DIR", member)
        .env_remove("CLIPPY_CONF_DIR")
        .env_remove("CARGO_REGISTRY_TOKEN")
        .args([
            "--edition=2024",
            "--crate-type=lib",
            "--emit=metadata",
            "--error-format=json",
            "--deny=clippy::disallowed_methods",
            "-o",
        ])
        .arg(dir.0.join("fixture.rmeta"))
        .arg(source);
    cmd
}

fn reject_methods(output: std::process::Output, expected: &[&str]) {
    let actual = lint_errors(&output).expect("Clippy reports only the expected lint");
    assert!(methods_match(&actual, expected), "{actual:?}");
}

fn methods_match(actual: &[String], expected: &[&str]) -> bool {
    actual.len() == expected.len()
        && expected
            .iter()
            .all(|method| actual.contains(&format!("use of a disallowed method `{method}`")))
}

fn lint_errors(output: &std::process::Output) -> Result<Vec<String>, String> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let errors = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|diag| {
            diag["level"] == "error" && diag["spans"].as_array().is_some_and(|v| !v.is_empty())
        })
        .collect::<Vec<_>>();
    if output.status.success()
        || errors.is_empty()
        || errors
            .iter()
            .any(|diag| diag["code"]["code"] != "clippy::disallowed_methods")
    {
        return Err(stderr.into_owned());
    }
    Ok(errors
        .iter()
        .filter_map(|diag| diag["message"].as_str().map(str::to_owned))
        .collect())
}

#[cfg(unix)]
#[test]
fn a_non_unicode_explicit_profile_does_not_fall_back() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    use std::process::Command;

    let scratch = std::env::temp_dir().join(format!("mdkg-profile-{}", std::process::id()));
    let profile = scratch.join(OsString::from_vec(b"machine-\xff.json".to_vec()));
    let output = Command::new(env!("CARGO_BIN_EXE_mdkg-xtask"))
        .arg("machine")
        .env("MDKG_MACHINE_PROFILE", profile)
        .env("XDG_CONFIG_HOME", &scratch)
        .env("XDG_STATE_HOME", &scratch)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("machine profile"),
        "{output:?}"
    );
}

fn read(rel: &str) -> Option<String> {
    let root: PathBuf = mdkg_xtask::checkout().expect("the checkout");
    match std::fs::read_to_string(root.join(rel)) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped: no {rel} in this tree");
            None
        }
        Err(e) => panic!("{rel}: {e}"),
    }
}

/// macOS uses packed debug info and leaves the runner up to the caller.
#[test]
fn cargo_leaves_the_runner_unset() {
    let text = read(".cargo/config.toml").expect(".cargo/config.toml is exported");
    let config: toml_edit::DocumentMut = text.parse().expect("valid TOML");
    let targets = config["target"].as_table().expect("a [target] table");
    for triple in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
        let target = &targets[triple];
        let flags: Vec<&str> = target["rustflags"]
            .as_array()
            .expect("rustflags")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(flags, ["-C", "split-debuginfo=packed"], "{triple}");
    }
    assert!(
        targets
            .iter()
            .all(|(_, target)| target.get("runner").is_none()),
        "the checkout configures a Cargo runner"
    );
}

/// An agent turn passes only the variables agents.defaults.env.allow names
/// (a name, or a prefix ending in *). The chain needs FIRST_LAUNCH_NEXT
/// beside the CARGO_TARGET_*_RUNNER it follows. The public export ships a
/// fresh graph, whose config has nothing to check.
#[test]
fn lane_turns_keep_the_chain() {
    let Some(text) = read(".mdkg/config.json") else {
        return;
    };
    let config: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    let Some(allow) = config["agents"]["defaults"]["env"]["allow"].as_array() else {
        eprintln!("skipped: this graph's config allows no agent environment");
        return;
    };
    let allowed = |name: &str| {
        allow.iter().filter_map(|p| p.as_str()).any(|p| {
            p == name
                || p.strip_suffix('*')
                    .is_some_and(|prefix| name.starts_with(prefix))
        })
    };
    for name in [
        "FIRST_LAUNCH_NEXT",
        mdkg_xtask::env::ARM_RUNNER,
        mdkg_xtask::env::X86_RUNNER,
    ] {
        assert!(
            allowed(name),
            "{name} isn't in agents.defaults.env.allow: {allow:?}"
        );
    }
}

#[test]
fn machine_report_has_one_decimal_identity_and_missing_preflight_creates_nothing() {
    use std::os::unix::fs::MetadataExt as _;
    let temp = mdkg_xtask::env::LinkedTmp::new().unwrap();
    let path = temp.linked.join("missing/test.lock");
    let profile = temp.linked.join("profile\ntest lock inode: 1:2");
    std::fs::write(
        &profile,
        serde_json::json!({"test_lock": path, "test_lock_required": true}).to_string(),
    )
    .unwrap();
    let machine = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_mdkg-xtask"))
            .arg("machine")
            .env("MDKG_MACHINE_PROFILE", &profile)
            .env("HOME", temp.linked.join("other"))
            .env("XDG_CONFIG_HOME", &temp.linked)
            .output()
            .unwrap()
    };
    let missing = machine();
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(!path.parent().unwrap().exists());
    std::fs::create_dir(path.parent().unwrap()).unwrap();
    let meta = std::fs::File::create_new(&path)
        .unwrap()
        .metadata()
        .unwrap();
    let spec = mdkg_api::host::machine_test_lock(|name| {
        (name == "MDKG_MACHINE_PROFILE").then(|| profile.clone().into())
    })
    .unwrap();
    let _held = mdkg_api::host::take_machine_test_lock(&spec, "fixture", "sha", None).unwrap();
    let out = machine();
    assert!(out.status.success(), "{out:?}");
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(report.contains("test lock required: true\n"));
    assert!(!report.contains("test lock slots"), "{report}");
    let matches: Vec<_> = report
        .split_inclusive('\n')
        .filter(|line| line.starts_with("test lock inode: "))
        .collect();
    assert_eq!(
        matches,
        [format!("test lock inode: {}:{}\n", meta.dev(), meta.ino())]
    );
}

#[test]
fn machine_report_has_one_inode_line_per_slot_in_slot_order() {
    use std::os::unix::fs::MetadataExt as _;
    let temp = mdkg_xtask::env::LinkedTmp::new().unwrap();
    let path = temp.linked.join("test.lock");
    let profile = temp.linked.join("machine.json");
    std::fs::write(
        &profile,
        serde_json::json!({"test_lock": path, "test_lock_required": true, "test_lock_slots": 3})
            .to_string(),
    )
    .unwrap();
    let machine = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_mdkg-xtask"))
            .arg("machine")
            .env("MDKG_MACHINE_PROFILE", &profile)
            .env("HOME", temp.linked.join("other"))
            .env("XDG_CONFIG_HOME", &temp.linked)
            .output()
            .unwrap()
    };
    let slot = |i: u32| match i {
        0 => path.clone(),
        i => temp.linked.join(format!("test.lock.slot{i}")),
    };
    std::fs::File::create_new(slot(0)).unwrap();
    std::fs::File::create_new(slot(1)).unwrap();
    // A missing configured slot refuses, prints nothing and creates nothing.
    let missing = machine();
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(!slot(2).exists());
    // F2: a foreign header in any slot refuses as a take would.
    std::fs::write(slot(2), "not a lock").unwrap();
    let foreign = machine();
    assert_eq!(foreign.status.code(), Some(1));
    assert!(foreign.stdout.is_empty());
    std::fs::remove_file(slot(2)).unwrap();
    std::fs::File::create_new(slot(2)).unwrap();
    let out = machine();
    assert!(out.status.success(), "{out:?}");
    let report = String::from_utf8(out.stdout).unwrap();
    assert!(
        report.contains("test lock slots: 3 (profile test_lock_slots)\n"),
        "{report}"
    );
    let lines: Vec<_> = report
        .lines()
        .filter(|line| line.starts_with("test lock inode: "))
        .map(str::to_owned)
        .collect();
    let expected: Vec<_> = (0..3)
        .map(|i| {
            let meta = std::fs::metadata(slot(i)).unwrap();
            format!("test lock inode: {}:{}", meta.dev(), meta.ino())
        })
        .collect();
    assert_eq!(lines, expected);
}
