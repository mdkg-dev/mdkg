use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use super::{GRAPH, Scratch, check_of, common, notes, strict_doctor};

#[path = "git_repair.rs"]
mod git_repair;

#[test]
fn onboarding_git_hooks() {
    use std::os::unix::fs::symlink;

    for on_ref in [false, true] {
        let s = Scratch::new();
        if on_ref {
            s.ref_mode("main");
        } else {
            s.checkout_graph("main");
        }
        let (code, v) = s.mdkg(&["install", "--json"]);
        assert_eq!(code, 0, "{v}");
        let doctor = strict_doctor(&s);
        let (code, v) = doctor();
        assert_eq!(code, 0, "{v}");
        assert_eq!(check_of(&v, "hooks")["status"], "skip", "{v}");

        let (code, v) = s.mdkg(&["install", "--enable", "hooks:git", "--json"]);
        assert_eq!(code, 0, "{v}");
        let (code, v) = doctor();
        assert_eq!(code, 0, "{v}");
        assert_eq!(check_of(&v, "hooks")["status"], "ok", "{v}");
        let fails = |can_reinstall: bool| {
            let (code, v) = doctor();
            assert_eq!(code, 2, "{v}");
            let hooks = check_of(&v, "hooks");
            assert_eq!(hooks["status"], "warning", "{v}");
            let hint = hooks["hint"].as_str().unwrap();
            assert_eq!(
                hint.contains("mdkg install --enable hooks:git"),
                can_reinstall,
                "{hooks}"
            );
            if !can_reinstall {
                assert!(
                    hint.contains("manually restore") || hint.contains("move it aside"),
                    "{hooks}"
                );
            }
            hooks["summary"].as_str().unwrap().to_owned()
        };
        let dir = s.repo().join(".git/mdkg/hooks/git");
        let chained = s.repo().join(".git/hooks/commit-msg");
        fs::create_dir_all(chained.parent().unwrap()).unwrap();
        fs::write(&chained, b"").unwrap();
        fs::set_permissions(&chained, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(fails(true).contains("commit-msg wrapper is missing"));
        fs::remove_file(&chained).unwrap();
        for name in ["pre-commit", "post-commit", "pre-push"] {
            let hook = dir.join(name);
            for mode in [0o644, 0o655] {
                fs::set_permissions(&hook, fs::Permissions::from_mode(mode)).unwrap();
                fails(true);
            }
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let hook = dir.join("pre-commit");
        let installed = fs::read_to_string(&hook).unwrap();
        fs::write(&hook, format!("{installed}\n")).unwrap();
        fails(true);
        fs::write(&hook, installed).unwrap();
        let saved = s.0.join("saved");
        fs::rename(&hook, &saved).unwrap();
        symlink(&saved, &hook).unwrap();
        fails(false);
        fs::remove_file(&hook).unwrap();
        fs::rename(&saved, &hook).unwrap();
        let record = dir.join("mdkg-binary");
        fs::rename(&record, &saved).unwrap();
        fails(true);
        fs::rename(&saved, &record).unwrap();
        let local = dir.join("previous-local-hooks-path");
        let original = fs::read(&local).unwrap();
        for invalid in ["\n", "invalid\n", "set \n"] {
            fs::write(&local, invalid).unwrap();
            assert!(fails(false).contains("previous-local-hooks-path"));
            let (code, v) = s.mdkg(&["install", "--enable", "hooks:git", "--json"]);
            assert_ne!(code, 0, "{v}");
            assert_eq!(fs::read_to_string(&local).unwrap(), invalid);
        }
        fs::write(&local, original).unwrap();
        let (code, v) = doctor();
        assert_eq!(code, 0, "{v}");
        fs::rename(&dir, &saved).unwrap();
        let summary = fails(false);
        assert!(
            summary.contains("folder")
                && summary.contains("previous-hooks-path")
                && summary.contains("previous-local-hooks-path"),
            "{summary}"
        );
        let (code, v) = s.mdkg(&["install", "--enable", "hooks:git", "--json"]);
        assert_ne!(code, 0, "{v}");
        // Neither record survived. Restore Git's original setting by hand.
        s.git(&["config", "--unset", "core.hooksPath"]);
        let (code, v) = s.mdkg(&["install", "--enable", "hooks:git", "--json"]);
        assert_eq!(code, 0, "{v}");
        let (code, v) = doctor();
        assert_eq!(code, 0, "{v}");
    }
}

#[test]
fn onboarding_mcp_commands() {
    let s = Scratch::new();
    s.ref_mode("main");
    let (code, v) = s.mdkg(&[
        "install",
        "--enable",
        "mcp:claude,mcp:codex,mcp:opencode",
        "--json",
    ]);
    assert_eq!(code, 0, "{v}");
    let doctor = strict_doctor(&s);
    let (code, v) = doctor();
    assert_eq!(code, 0, "{v}");
    for file in [".mcp.json", ".codex/config.toml", "opencode.json"] {
        let path = s.repo().join(file);
        let original = fs::read_to_string(&path).unwrap();
        // The last quoted mcp is the argument, after OpenCode's mcp key.
        let (before, after) = original.rsplit_once("\"mcp\"").unwrap();
        let disabled = match file {
            ".codex/config.toml" => format!("{original}\nenabled = false\n"),
            "opencode.json" => original.replace("\"enabled\": true", "\"enabled\": false"),
            _ => original.replace("\"command\":", "\"enabled\": false, \"command\":"),
        };
        for changed in [
            format!("{before}\"--version\"{after}"),
            format!("{before}\"mcp\", \"--version\"{after}"),
            disabled,
        ] {
            assert_ne!(changed, original);
            fs::write(&path, changed).unwrap();
            let (code, v) = doctor();
            assert_eq!(code, 2, "{file}: {v}");
            let mcp = check_of(&v, "mcp");
            assert_eq!(mcp["status"], "warning", "{v}");
            assert!(mcp["summary"].as_str().unwrap().contains(file), "{v}");
        }
        fs::write(&path, original).unwrap();
    }
}

const ENABLE_GIT: &[&str] = &["install", "--enable", "hooks:git", "--json"];

#[test]
fn repair_keeps_the_previous_hook_and_undo_path() {
    let s = Scratch::new();
    s.ref_mode("main");
    let previous = s.repo().join(".githooks/pre-commit");
    fs::create_dir(s.repo().join(".githooks")).unwrap();
    fs::write(&previous, "#!/bin/sh\nexit 2\n").unwrap();
    fs::set_permissions(&previous, fs::Permissions::from_mode(0o755)).unwrap();
    s.git(&["config", "core.hooksPath", ".githooks"]);
    let run_hook = || {
        s.isolated(&mut Command::new("git"))
            .current_dir(s.repo())
            .args(["hook", "run", "pre-commit"])
            .output()
            .unwrap()
            .status
            .code()
    };
    let doctor = strict_doctor(&s);
    let dir = s.repo().join(".git/mdkg/hooks/git");
    for name in ["previous-local-hooks-path", "previous-hooks-path"] {
        let (code, v) = s.mdkg(ENABLE_GIT);
        assert_eq!(code, 0, "{v}");
        let (code, v) = doctor();
        assert_eq!(code, 0, "{v}");
        assert_eq!(run_hook(), Some(2));
        let wrapper = fs::read(dir.join("pre-commit")).unwrap();
        let record = dir.join(name);
        let saved = fs::read(&record).unwrap();
        fs::remove_file(&record).unwrap();
        for request in [&["install", "--json"][..], ENABLE_GIT] {
            let (code, v) = s.mdkg(request);
            assert_ne!(code, 0, "{v}");
            let message = v.to_string();
            assert!(
                message.contains(name) && message.contains("manually restore"),
                "{v}"
            );
            assert!(!record.exists());
            assert_eq!(fs::read(dir.join("pre-commit")).unwrap(), wrapper);
        }
        assert_eq!(run_hook(), Some(2));
        let (code, v) = doctor();
        assert_eq!(code, 2, "{v}");
        let row = check_of(&v, "hooks");
        assert!(row["summary"].as_str().unwrap().contains(name), "{row}");
        let hint = row["hint"].as_str().unwrap();
        assert!(
            hint.contains("manually restore") && !hint.contains("install --enable"),
            "{row}"
        );
        if name == "previous-local-hooks-path" {
            fs::write(record, saved).unwrap();
        }
    }
    // The local record is enough for undo, even with the chain record missing.
    let (code, v) = s.mdkg(&["install", "--undo", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(s.config("core.hooksPath").as_deref(), Some(".githooks"));
    assert_eq!(run_hook(), Some(2));
}

#[test]
fn empty_hooks_path_refuses_before_writes_in_both_modes() {
    for on_ref in [false, true] {
        let s = Scratch::new();
        if on_ref {
            s.ref_mode("main");
        } else {
            s.checkout_graph("main");
        }
        s.git(&["config", "core.hooksPath", ""]);
        let graph = || {
            if on_ref {
                s.git(&["rev-parse", GRAPH])
            } else {
                fs::read_to_string(s.repo().join(".mdkg/config.json")).unwrap()
            }
        };
        let before = graph();
        let dir = s.repo().join(".git/mdkg/hooks/git");
        for request in [&[ENABLE_GIT, &["--dry-run"]].concat()[..], ENABLE_GIT] {
            let (code, v) = s.mdkg(request);
            assert_ne!(code, 0, "{v}");
            assert!(v.to_string().contains("core.hooksPath is empty"), "{v}");
            assert_eq!(graph(), before);
            assert_eq!(s.config("core.hooksPath").as_deref(), Some(""));
            assert!(!dir.exists());
        }
        s.git(&["config", "--unset", "core.hooksPath"]);
        let (code, v) = s.mdkg(ENABLE_GIT);
        assert_eq!(code, 0, "{v}");
        let local = dir.join("previous-local-hooks-path");
        assert_eq!(fs::read_to_string(&local).unwrap(), "unset\n");
        let doctor = strict_doctor(&s);
        let (code, v) = doctor();
        assert_eq!(code, 0, "{v}");
        s.git(&["config", "core.hooksPath", ""]);
        let (code, v) = doctor();
        assert_eq!(code, 2, "{v}");
        assert!(
            check_of(&v, "hooks")
                .to_string()
                .contains("core.hooksPath is empty"),
            "{v}"
        );
        let hint = check_of(&v, "hooks")["hint"].as_str().unwrap();
        assert!(
            hint.contains("Unset") && !hint.contains("install --enable"),
            "{hint}"
        );
        let (code, v) = s.mdkg(ENABLE_GIT);
        assert_ne!(code, 0, "{v}");
        assert_eq!(fs::read_to_string(local).unwrap(), "unset\n");
    }
}

#[test]
fn mcp_requires_an_owner_executable_file_for_each_harness() {
    let s = Scratch::new();
    s.ref_mode("main");
    let server = s.0.join("server");
    fs::write(&server, "#!/bin/sh\nexit 0\n").unwrap();
    let (code, v) = s.mdkg(&[
        "install",
        "--enable",
        "mcp:claude,mcp:codex,mcp:opencode",
        "--binary",
        server.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(code, 0, "{v}");
    let doctor = strict_doctor(&s);
    let rejected = || {
        let (code, v) = doctor();
        assert_eq!(code, 2, "{v}");
        let row = check_of(&v, "mcp");
        assert_eq!(row["status"], "warning", "{row}");
        for file in [".mcp.json", ".codex/config.toml", "opencode.json"] {
            assert!(row["summary"].as_str().unwrap().contains(file), "{row}");
        }
    };
    for mode in [0o644, 0o655] {
        fs::set_permissions(&server, fs::Permissions::from_mode(mode)).unwrap();
        rejected();
    }
    fs::set_permissions(&server, fs::Permissions::from_mode(0o700)).unwrap();
    let (code, v) = doctor();
    assert_eq!(code, 0, "{v}");
    fs::remove_file(&server).unwrap();
    fs::create_dir(&server).unwrap();
    rejected();
}

#[test]
fn professional_doctor_distinguishes_tracked_and_writable_integrations() {
    let s = Scratch::new();
    s.checkout_graph("main");
    let mcp = ".mcp.json";
    let hooks = ".codex/hooks.json";
    fs::create_dir_all(s.repo().join(".codex")).unwrap();
    for file in [mcp, hooks] {
        fs::write(s.repo().join(file), "{}\n").unwrap();
    }
    s.git(&["add", mcp, hooks]);
    s.git(&["config", "user.name", "Graph Test"]);
    s.git(&["config", "user.email", "graph@example.invalid"]);
    s.git(&["commit", "-qm", "project configuration"]);
    let remote = s.0.join("graph.git");
    common::test_git::init_with(&remote, "main", &["--bare"]);
    s.git(&["remote", "add", "graph", &remote.to_string_lossy()]);
    let (code, v) = s.mdkg(&[
        "install",
        "--setup",
        "professional",
        "--graph-remote",
        "graph",
        "--json",
    ]);
    assert_eq!(code, 0, "{v}");
    let enable = ["install", "--enable", "mcp:claude,hooks:codex", "--json"];
    let (code, v) = s.mdkg(&enable);
    assert_eq!(code, 0, "{v}");
    let doctor = strict_doctor(&s);
    let (code, v) = doctor();
    assert_eq!(code, 2, "{v}");
    for (name, file, remedy) in [
        ("mcp", mcp, "mdkg mcp"),
        ("hooks", hooks, ".mdkg/hooks/codex/hooks.json"),
    ] {
        assert_eq!(fs::read_to_string(s.repo().join(file)).unwrap(), "{}\n");
        let row = check_of(&v, name);
        assert_eq!(row["status"], "warning", "{row}");
        let hint = row["hint"].as_str().unwrap();
        assert!(hint.contains(&format!("preserves tracked {file}")), "{row}");
        assert!(
            hint.contains(remedy) && !hint.contains("mdkg install"),
            "{row}"
        );
    }
    s.git(&["rm", "--cached", mcp, hooks]);
    // Untracked links are also preserved. Neither check should send the
    // user back to an install that cannot update its target.
    for file in [mcp, hooks] {
        let path = s.repo().join(file);
        let saved = path.with_extension("original");
        fs::rename(&path, &saved).unwrap();
        std::os::unix::fs::symlink(saved, path).unwrap();
    }
    let (code, v) = doctor();
    assert_eq!(code, 2, "{v}");
    for (name, file) in [("mcp", mcp), ("hooks", hooks)] {
        let row = check_of(&v, name);
        let hint = row["hint"].as_str().unwrap();
        assert!(
            hint.contains(file) && hint.contains("linked") && hint.contains("preserves"),
            "{row}"
        );
        assert!(!row.to_string().contains("mdkg install"), "{row}");
        let path = s.repo().join(file);
        fs::remove_file(&path).unwrap();
        fs::rename(path.with_extension("original"), path).unwrap();
    }
    let (_, v) = doctor();
    for name in ["mcp", "hooks"] {
        let row = check_of(&v, name);
        let hint = row["hint"].as_str().unwrap();
        assert!(
            hint.contains("mdkg install") && !hint.contains("tracked"),
            "{row}"
        );
    }
    let (code, v) = s.mdkg(&enable);
    assert_eq!(code, 0, "{v}");
    let (_, v) = doctor();
    for name in ["mcp", "hooks"] {
        assert_eq!(check_of(&v, name)["status"], "ok", "{v}");
    }
}

#[test]
fn missing_local_record_refuses_disable_and_undo_before_changes() {
    let s = Scratch::new();
    s.ref_mode("main");
    s.git(&["config", "core.hooksPath", ".githooks"]);
    let (code, v) = s.mdkg(&["install", "--enable", "hooks:git,mcp:claude", "--json"]);
    assert_eq!(code, 0, "{v}");
    let mcp = s.repo().join(".mcp.json");
    let before = fs::read(&mcp).unwrap();
    let tip = s.git(&["rev-parse", GRAPH]);
    let hooks_path = s.config("core.hooksPath");
    let record = s
        .repo()
        .join(".git/mdkg/hooks/git/previous-local-hooks-path");
    let saved = fs::read(&record).unwrap();
    fs::remove_file(&record).unwrap();
    for args in [
        &["install", "--disable", "hooks:git,mcp:claude", "--json"][..],
        &["install", "--undo", "--json"],
    ] {
        let (code, v) = s.mdkg(args);
        assert_ne!(code, 0, "{v}");
        assert!(v.to_string().contains("previous-local-hooks-path"), "{v}");
        assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
        assert_eq!(s.config("core.hooksPath"), hooks_path);
        assert_eq!(fs::read(&mcp).unwrap(), before);
    }
    fs::write(record, saved).unwrap();
    let (code, v) = s.mdkg(&["install", "--undo", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(s.config("core.hooksPath").as_deref(), Some(".githooks"));
    assert!(!mcp.exists());
}

#[test]
fn deleted_git_hooks_folder_refuses_undo_and_disable_before_changes() {
    let s = Scratch::new();
    s.ref_mode("main");
    s.git(&["config", "core.hooksPath", ".githooks"]);
    let (code, v) = s.mdkg(&["install", "--enable", "hooks:git,mcp:claude", "--json"]);
    assert_eq!(code, 0, "{v}");
    let dir = s.repo().join(".git/mdkg/hooks/git");
    let mcp = s.repo().join(".mcp.json");
    let before = fs::read(&mcp).unwrap();
    let tip = s.git(&["rev-parse", GRAPH]);
    let installed = s.config("core.hooksPath");
    let other = s.0.join("other");
    s.git(&["worktree", "add", "-qb", "other", other.to_str().unwrap()]);
    let (code, v) = s.mdkg_in(&other, &["install", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        notes(&v).contains("hooks:git listed but not installed here"),
        "{v}"
    );
    fs::rename(&dir, s.0.join("saved")).unwrap();

    for args in [&["install", "--json"][..], &["install", "--undo", "--json"]] {
        let (code, v) = s.mdkg_in(&other, args);
        assert_ne!(code, 0, "{v}");
        let diagnostic = v["diagnostics"].to_string();
        for part in ["installed-from", "every worktree", "manually restore"] {
            assert!(diagnostic.contains(part), "{v}");
        }
        assert!(other.join(".mcp.json").is_file());
        assert_eq!(s.config("core.hooksPath"), installed);
    }

    for request in [
        &["install", "--undo", "--dry-run", "--json"][..],
        &["install", "--undo", "--json"],
        &["install", "--disable", "hooks:git", "--json"],
    ] {
        let (code, v) = s.mdkg(request);
        assert_ne!(code, 0, "{v}");
        let diagnostic = v["diagnostics"].to_string();
        for part in [
            "folder",
            "previous-local-hooks-path",
            "manually restore",
            "core.hooksPath",
        ] {
            assert!(diagnostic.contains(part), "{v}");
        }
        assert_eq!(fs::read(&mcp).unwrap(), before);
        assert_eq!(s.config("core.hooksPath"), installed);
        assert_eq!(s.git(&["rev-parse", GRAPH]), tip);
        assert!(!dir.exists());
    }

    s.git(&["config", "core.hooksPath", ".githooks"]);
    let (code, v) = s.mdkg(&["install", "--undo", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!mcp.exists());
    assert_eq!(s.config("core.hooksPath").as_deref(), Some(".githooks"));
}

#[test]
fn unrelated_projection_changes_leave_damaged_git_hooks_alone() {
    for on_ref in [false, true] {
        let s = Scratch::new();
        if on_ref {
            s.ref_mode("main");
        } else {
            s.checkout_graph("main");
        }
        s.git(&["config", "core.hooksPath", ".githooks"]);
        let (code, v) = s.mdkg(&["install", "--enable", "hooks:git,mcp:claude", "--json"]);
        assert_eq!(code, 0, "{v}");
        let dir = s.repo().join(".git/mdkg/hooks/git");
        let wrapper = fs::read(dir.join("pre-commit")).unwrap();
        let path = s.config("core.hooksPath");
        let record = dir.join("previous-hooks-path");
        let saved = fs::read(&record).unwrap();
        fs::remove_file(&record).unwrap();
        for (action, name) in [("--enable", "mcp:codex"), ("--disable", "mcp:claude")] {
            for dry in [true, false] {
                let mut args = vec!["install", action, name, "--json"];
                if dry {
                    args.push("--dry-run");
                }
                let (code, v) = s.mdkg(&args);
                assert_eq!(code, 0, "{v}");
                let note = notes(&v);
                assert!(note.contains("previous-hooks-path"), "{v}");
                assert!(
                    note.contains("from backup") && note.contains("manually restore"),
                    "{v}"
                );
                assert!(!record.exists());
                assert_eq!(s.config("core.hooksPath"), path);
                assert_eq!(fs::read(dir.join("pre-commit")).unwrap(), wrapper);
            }
        }
        assert!(s.repo().join(".codex/config.toml").is_file());
        let claude = fs::read_to_string(s.repo().join(".mcp.json")).unwrap_or_default();
        assert!(!claude.contains("mdkg"), "{claude}");
        for request in [
            &["install", "--json"][..],
            &["install", "--hooks", "--enable", "mcp:claude", "--json"],
            &["install", "--enable", "hooks:git,mcp:claude", "--json"],
        ] {
            let (code, v) = s.mdkg(request);
            assert_ne!(code, 0, "{v}");
            assert!(v.to_string().contains("previous-hooks-path"), "{v}");
        }
        fs::write(record, saved).unwrap();
        let (code, v) = s.mdkg(&["install", "--json"]);
        assert_eq!(code, 0, "{v}");
        assert!(!notes(&v).contains("previous-hooks-path"), "{v}");
    }
}

#[test]
fn professional_doctor_preserves_files_when_git_cannot_read_tracking() {
    let s = Scratch::new();
    s.code("main");
    let root = s.repo();
    let context = mdkg_api::doctor::CheckContext {
        root: &root,
        projection_root: &root,
        projections: &mdkg_session::projection::Projections::of(&["mcp:claude"]),
        graph_tip: None,
        professional: true,
    };
    let file = ".mcp.json";
    fs::write(root.join(file), "{}\n").unwrap();
    assert_eq!(context.preservation_note(file), None);
    // Make ls-files fail for this scratch repository only.
    fs::write(root.join(".git/index"), "invalid index").unwrap();
    let note = context.preservation_note(file).unwrap();
    assert!(
        note.contains(file) && note.contains("cannot verify Git tracking"),
        "{note}"
    );
}

#[test]
fn doctor_withholds_harness_install_until_git_refusal_is_resolved() {
    let s = Scratch::new();
    s.ref_mode("main");
    let (code, v) = s.mdkg(&["install", "--enable", "hooks:git,hooks:claude", "--json"]);
    assert_eq!(code, 0, "{v}");
    let installed = s.config("core.hooksPath").unwrap();
    fs::write(s.repo().join(".claude/settings.local.json"), "{}\n").unwrap();
    let doctor = strict_doctor(&s);
    for path in ["", &installed] {
        s.git(&["config", "core.hooksPath", path]);
        let (code, v) = doctor();
        assert_eq!(code, 2, "{v}");
        let hooks = check_of(&v, "hooks");
        let summary = hooks["summary"].as_str().unwrap();
        assert!(summary.contains(".claude/settings.local.json"), "{hooks}");
        let hint = hooks["hint"].as_str().unwrap();
        if path.is_empty() {
            assert!(hint.contains("Unset"), "{hooks}");
            assert!(!hint.contains("mdkg install"), "{hooks}");
        } else {
            assert!(
                hint.contains("mdkg install --enable hooks:claude"),
                "{hooks}"
            );
        }
    }
}
