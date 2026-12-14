use std::fs;

use super::{Scratch, check_of, strict_doctor};

#[test]
fn doctor_keeps_a_working_harness_install_when_git_repair_can_be_deferred() {
    for missing in ["previous-hooks-path", "previous-local-hooks-path", "folder"] {
        let s = Scratch::new();
        s.ref_mode("main");
        let (code, v) = s.mdkg(&["install", "--enable", "hooks:git,hooks:claude", "--json"]);
        assert_eq!(code, 0, "{v}");
        let target = ".claude/settings.local.json";
        fs::write(s.repo().join(target), "{}\n").unwrap();
        let installed = s.config("core.hooksPath");
        let dir = s.repo().join(".git/mdkg/hooks/git");
        let lost = if missing == "folder" {
            dir
        } else {
            dir.join(missing)
        };
        fs::rename(&lost, s.0.join("saved")).unwrap();

        let doctor = strict_doctor(&s);
        let (code, v) = doctor();
        assert_eq!(code, 2, "{v}");
        let hooks = check_of(&v, "hooks");
        let summary = hooks["summary"].as_str().unwrap();
        assert!(
            summary.contains(target) && summary.contains(missing),
            "{hooks}"
        );
        let hint = hooks["hint"].as_str().unwrap();
        assert!(hint.contains("manually restore"), "{hooks}");
        assert!(
            hint.contains("`mdkg install --enable hooks:claude`"),
            "{hooks}"
        );

        let (code, v) = s.mdkg(&["install", "--enable", "hooks:claude", "--json"]);
        assert_eq!(code, 0, "{v}");
        assert_eq!(s.config("core.hooksPath"), installed);
        assert!(!lost.exists());
        let (code, v) = doctor();
        assert_eq!(code, 2, "{v}");
        let hooks = check_of(&v, "hooks");
        let summary = hooks["summary"].as_str().unwrap();
        assert!(
            summary.contains(missing) && !summary.contains(target),
            "{hooks}"
        );
        assert!(
            !hooks["hint"].as_str().unwrap().contains("mdkg install"),
            "{hooks}"
        );
    }
}

#[test]
fn doctor_respects_the_worktrees_git_opt_in_for_harness_repairs() {
    let s = Scratch::new();
    s.ref_mode("main");
    let owner = s.repo();
    let other = s.0.join("other");
    s.git(&["worktree", "add", "-qb", "other", other.to_str().unwrap()]);
    let (code, v) = s.mdkg(&["install", "--enable", "hooks:git,hooks:claude", "--json"]);
    assert_eq!(code, 0, "{v}");
    let repair = ["install", "--enable", "hooks:claude", "--json"];
    let (code, v) = s.mdkg_in(&other, &repair);
    assert_eq!(code, 0, "{v}");
    s.git(&["config", "core.hooksPath", ""]);

    let check = |root: &std::path::Path, can_repair: bool| {
        let target = root.join(".claude/settings.local.json");
        fs::write(&target, "{}\n").unwrap();
        let (code, v) = s.mdkg_in(root, &["doctor", "--strict", "--json"]);
        assert_eq!(code, 2, "{v}");
        let hooks = check_of(&v, "hooks");
        let hint = hooks["hint"].as_str().unwrap();
        assert!(hint.contains("Unset"), "{hooks}");
        assert_eq!(
            hint.contains("`mdkg install --enable hooks:claude`"),
            can_repair,
            "{hooks}"
        );
        let (code, v) = s.mdkg_in(root, &repair);
        assert_eq!(code == 0, can_repair, "{v}");
        if !can_repair {
            assert!(v.to_string().contains("core.hooksPath is empty"), "{v}");
        }
        assert_eq!(
            fs::read_to_string(target).unwrap().contains("mdkg"),
            can_repair
        );
        assert_eq!(s.config("core.hooksPath").as_deref(), Some(""));
    };
    check(&other, true);
    check(&owner, false);

    // An interrupted disable can leave the owner marker in place after the
    // local opt-out has been recorded, with Git still listed on the graph.
    let undo = mdkg_session::install::record::undo_dir(&owner.join(".git/mdkg/install"), &owner);
    mdkg_run::install::mark_hooks_off(&owner, &undo, &["hooks:git"]).unwrap();
    check(&owner, true);

    // A replacement checkout at this path doesn't inherit that opt-out.
    fs::rename(owner.join(".git/mdkg-checkout-id"), s.0.join("old-id")).unwrap();
    check(&owner, false);
}
