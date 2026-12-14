use super::*;

/// `export-check --receipt`'s pinned binary: opaque bytes the public
/// export ships, which only the head's rules file pins.
const PINNED: [u8; 5] = [0x30, 0x82, 0x00, 0x01, 0xff];

impl World {
    /// The export as a public export with a pinned binary, receipted for
    /// HEAD; returns the rules that pin it.
    fn pinned_export(&self) -> crate::leaks::Rules {
        self.reset();
        write(
            &self.dir.join("schemas/node.json"),
            b"{\"example\": \"(`task-4`)\"}\n",
        );
        write(&self.dir.join("data/fixture.bin"), &PINNED);
        self.receipt_for(&self.head);
        let rules = format!(
            "[[rule]]\nid = \"synthetic\"\nkind = \"exact\"\npattern = \"zorblax\"\ncase_insensitive = true\nnormalize_escapes = true\n\n[[binary_fixture]]\npath = \"data/fixture.bin\"\nsha256 = \"{}\"\nreason = \"fixture\"\n",
            crate::leaks::tree::sha256_hex(&PINNED)
        );
        crate::leaks::parse_bytes("rules", rules.as_bytes())
            .unwrap()
            .0
    }

    /// `export-check --receipt` over the export with the real policy and
    /// `rules`.
    fn export_check(
        &self,
        rules: Option<&crate::leaks::Rules>,
    ) -> Result<receipted::Checked, Failure> {
        let env = |name: &str| self.vars.get(name).cloned();
        let args = receipted::Args {
            dir: &self.dir,
            receipt: &self.receipt,
        };
        receipted::run(&self.outer, &args, &env, |dir| {
            crate::export::scan::check_with_rules(dir, rules)
        })
    }

    /// `export-check --receipt` refused with `code` before its scan.
    fn export_check_refused(&self, code: u8, case: &str) -> String {
        let env = |name: &str| self.vars.get(name).cloned();
        let args = receipted::Args {
            dir: &self.dir,
            receipt: &self.receipt,
        };
        let result = receipted::run(&self.outer, &args, &env, |_| {
            panic!("{case}: scanned after a refusal")
        });
        let Err(Failure::Exit(got, message)) = result else {
            panic!("{case}: {result:?}");
        };
        assert_eq!(got, code, "{case}: {message}");
        message
    }
}

#[test]
fn export_check_with_a_receipt_judges_pinned_binaries_by_the_heads_rules() {
    let world = World::new();
    let rules = world.pinned_export();
    let checked = world.export_check(Some(&rules)).unwrap();
    assert_eq!(checked.head, world.head);
    let digest = export_receipt::digest(&world.dir, &Limits::default()).unwrap();
    assert_eq!(checked.digested, digest);
    let receipt = Receipt::parse(&std::fs::read(&world.receipt).unwrap()).unwrap();
    assert_eq!(receipt.tree_digest(), digest.hex);

    // The public export alone (no pin map) refuses the pinned binary: the
    // guest's failure this form exists for.
    let Err(Failure::Gate(message)) = world.export_check(None) else {
        panic!("a pinned binary passed with no pin map");
    };
    assert!(
        message.contains(
            "data/fixture.bin: binary or non-UTF-8 file requires an exact export exception"
        ),
        "{message}"
    );

    // A policy violation in a receipted export fails the gate (exit 1).
    write(
        &world.dir.join("README.md"),
        b"See [gone](docs/missing.md).\n",
    );
    world.receipt_for(&world.head);
    let Err(Failure::Gate(message)) = world.export_check(Some(&rules)) else {
        panic!("a broken link passed");
    };
    assert!(
        message.contains("README.md:1: broken local link"),
        "{message}"
    );

    // So does a private-rule match.
    write(&world.dir.join("README.md"), b"by Zorblax\n");
    world.receipt_for(&world.head);
    let Err(Failure::Gate(message)) = world.export_check(Some(&rules)) else {
        panic!("a private-rule match passed");
    };
    assert!(message.contains("leaks.found"), "{message}");

    // And a pinned binary whose bytes moved.
    world.pinned_export();
    write(&world.dir.join("data/fixture.bin"), b"\0moved");
    world.receipt_for(&world.head);
    let Err(Failure::Gate(message)) = world.export_check(Some(&rules)) else {
        panic!("a moved pinned binary passed");
    };
    assert!(
        message.contains("data/fixture.bin: pinned binary does not match its SHA-256"),
        "{message}"
    );
    world.no_git("export-check");
}

#[test]
fn export_check_receipt_refusals_scan_nothing() {
    let mut world = World::new();
    world.pinned_export();
    std::fs::remove_file(&world.receipt).unwrap();
    world.export_check_refused(exit::NO_RECEIPT, "no file");
    let real = world.base().join("real.json");
    world.receipt_for(&world.head);
    std::fs::rename(&world.receipt, &real).unwrap();
    std::os::unix::fs::symlink(&real, &world.receipt).unwrap();
    world.export_check_refused(exit::INVALID, "a link");
    std::fs::remove_file(&world.receipt).unwrap();
    for (bytes, code, case) in [
        (b"{not json".to_vec(), exit::INVALID, "not JSON"),
        (b"".to_vec(), exit::INVALID, "empty"),
        (
            br#"{"schema":"mdkg.export.receipt.v2","anything":1}"#.to_vec(),
            exit::SCHEMA,
            "another schema",
        ),
    ] {
        std::fs::write(&world.receipt, &bytes).unwrap();
        world.export_check_refused(code, case);
    }

    world.receipt_for(&"0".repeat(40));
    let message = world.export_check_refused(exit::HEAD, "another head");
    assert!(message.contains(&world.head), "{message}");
    world.receipt_for(&world.head);
    write(&world.outer.join("scripts/rules.toml"), b"x");
    world.export_check_refused(exit::HEAD, "a checkout that isn't exactly HEAD");
    std::fs::remove_dir_all(world.outer.join("scripts")).unwrap();

    write(&world.dir.join("late.md"), b"# Late\n");
    let message = world.export_check_refused(exit::DIGEST, "a file after the receipt");
    assert!(message.contains("the receipt's"), "{message}");
    std::fs::remove_file(world.dir.join("late.md")).unwrap();
    std::fs::create_dir(world.dir.join(".git")).unwrap();
    world.export_check_refused(exit::TREE, "a .git in the export");
    std::fs::remove_dir(world.dir.join(".git")).unwrap();
    let missing = world.base().join("nowhere");
    let args = receipted::Args {
        dir: &missing,
        receipt: &world.receipt,
    };
    let env = |name: &str| world.vars.get(name).cloned();
    let result = receipted::run(&world.outer, &args, &env, |_| panic!("scanned"));
    assert!(
        matches!(result, Err(Failure::Exit(exit::TREE, _))),
        "{result:?}"
    );

    let profile = std::fs::read_to_string(&world.profile).unwrap();
    let with = |extra: &str| profile.replacen('{', &format!("{{{extra}, "), 1);
    world.set_profile(&with(r#""ci_env_max_entries": 2"#));
    world.export_check_refused(exit::BUDGET, "the entry budget");
    world.set_profile(&with(r#""ci_env_max_bytes": 0"#));
    world.export_check_refused(exit::NOT_CI, "an invalid budget");
    world.set_profile(&profile);
    let missing = world.base().join("missing.json").into_os_string();
    world.vars.insert("MDKG_MACHINE_PROFILE".into(), missing);
    world.export_check_refused(exit::NOT_CI, "a missing explicit profile");
}

#[test]
fn export_check_refuses_an_export_that_changes_during_its_scan() {
    let world = World::new();
    world.pinned_export();
    let env = |name: &str| world.vars.get(name).cloned();
    let args = receipted::Args {
        dir: &world.dir,
        receipt: &world.receipt,
    };
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |_verified_dir| {
        std::fs::write(live.join("README.md"), b"swapped\n").map_err(|e| e.to_string())
    });
    let Err(Failure::Exit(code, message)) = result else {
        panic!("{result:?}");
    };
    assert_eq!(code, exit::CHANGED, "{message}");
    assert!(message.contains("changed during its check"), "{message}");
}

#[test]
fn export_check_scans_the_receipt_verified_snapshot_against_transient_swaps() {
    let world = World::new();
    let rules = world.pinned_export();
    // Plant a leak in the receipted tree, then transiently swap the live file
    // to clean text during the scan and restore the leaky bytes before the
    // final digest. The scanner must read the verified snapshot and still
    // catch the receipted leak.
    let leaky = b"See [guide](docs/guide.md) by Zorblax.\n";
    write(&world.dir.join("docs/guide.md"), b"# Guide\n");
    write(&world.dir.join("README.md"), leaky);
    world.receipt_for(&world.head);

    let env = |name: &str| world.vars.get(name).cloned();
    let args = receipted::Args {
        dir: &world.dir,
        receipt: &world.receipt,
    };
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |verified_dir| {
        assert_ne!(
            verified_dir,
            live.as_path(),
            "scan must run on a private snapshot, not the live export path"
        );
        let mode = std::fs::symlink_metadata(verified_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "snapshot directory must be private 0700");

        std::fs::write(live.join("README.md"), b"See [guide](docs/guide.md).\n").unwrap();
        let outcome = crate::export::scan::check_with_rules(verified_dir, Some(&rules));
        std::fs::write(live.join("README.md"), leaky).unwrap();
        outcome
    });
    let Err(Failure::Gate(message)) = result else {
        panic!("transient swap hid a receipted leak: {result:?}");
    };
    assert!(message.contains("leaks.found"), "{message}");
}

#[test]
fn export_check_refuses_swapped_root_inode_with_identical_bytes() {
    let world = World::new();
    let rules = world.pinned_export();
    let env = |name: &str| world.vars.get(name).cloned();
    let args = receipted::Args {
        dir: &world.dir,
        receipt: &world.receipt,
    };
    let live = world.dir.clone();
    let backup = world.base().join("x-old");
    let result = receipted::run(&world.outer, &args, &env, |verified_dir| {
        let outcome = crate::export::scan::check_with_rules(verified_dir, Some(&rules));
        // Replace `world.dir` with a brand-new folder holding identical bytes:
        // same digest, different root FileId.
        std::fs::rename(&live, &backup).unwrap();
        write(&live.join("README.md"), b"hello\n");
        write(&live.join("src/a.rs"), b"fn main() {}\n");
        write(
            &live.join("schemas/node.json"),
            b"{\"example\": \"(`task-4`)\"}\n",
        );
        write(&live.join("data/fixture.bin"), &PINNED);
        outcome
    });
    let Err(Failure::Exit(code, message)) = result else {
        panic!("root inode swap was not refused: {result:?}");
    };
    assert_eq!(code, exit::CHANGED, "{message}");
}

#[test]
fn export_check_post_scan_binding_failures_override_findings_and_exit_17() {
    let world = World::new();
    world.pinned_export();
    let env = |name: &str| world.vars.get(name).cloned();
    let args = receipted::Args {
        dir: &world.dir,
        receipt: &world.receipt,
    };

    // 1. Simultaneous scan finding + live export content mutation -> exit 17 (not 1).
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |_| {
        std::fs::write(live.join("README.md"), b"mutated\n").unwrap();
        Err("simulated scan finding".into())
    });
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "finding + tree change must exit 17: {result:?}"
    );

    // 2. Simultaneous scan finding + outer checkout becomes dirty -> exit 17 (not 1 or 13).
    world.pinned_export();
    let outer = world.outer.clone();
    let result = receipted::run(&world.outer, &args, &env, |_| {
        write(&outer.join("dirty.txt"), b"untracked\n");
        Err("simulated scan finding".into())
    });
    std::fs::remove_file(world.outer.join("dirty.txt")).unwrap();
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "finding + dirty outer checkout must exit 17: {result:?}"
    );

    // 3. Final tree removed during scan -> exit 17 (not 14 or 1).
    world.pinned_export();
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |_| {
        std::fs::remove_dir_all(&live).unwrap();
        Err("simulated scan finding".into())
    });
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "removed final tree must exit 17: {result:?}"
    );

    // 4. Final tree replaced with a symlink during scan (including trailing slash) -> exit 17 (not 14).
    world.pinned_export();
    let live = world.dir.clone();
    let moved = world.base().join("moved-export");
    let with_slash = PathBuf::from(format!("{}/", world.dir.display()));
    let slash_args = receipted::Args {
        dir: &with_slash,
        receipt: &world.receipt,
    };
    let result = receipted::run(&world.outer, &slash_args, &env, |_| {
        std::fs::rename(&live, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &live).unwrap();
        Ok(())
    });
    let _ = std::fs::remove_file(&world.dir);
    let _ = std::fs::remove_dir_all(&moved);
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "symlinked final tree must exit 17: {result:?}"
    );

    // 5. Final tree grows special entry (.git) during scan -> exit 17 (not 14).
    world.pinned_export();
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |_| {
        std::fs::create_dir(live.join(".git")).unwrap();
        Ok(())
    });
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "special entry in final tree must exit 17: {result:?}"
    );

    // 6. Final tree exceeds entry budget during scan -> exit 17 (not 16).
    let world = World::new();
    world.pinned_export();
    let profile = std::fs::read_to_string(&world.profile).unwrap();
    let tight = profile.replacen('{', r#"{"ci_env_max_entries": 8, "#, 1);
    world.set_profile(&tight);
    let env = |name: &str| world.vars.get(name).cloned();
    let args = receipted::Args {
        dir: &world.dir,
        receipt: &world.receipt,
    };
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |_| {
        for i in 0..5 {
            write(&live.join(format!("extra_{i}.txt")), b"x\n");
        }
        Ok(())
    });
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "budget overflow in final tree must exit 17: {result:?}"
    );
}

#[test]
fn receipt_parse_refusals_do_not_leak_raw_input_values() {
    let world = World::new();
    world.pinned_export();
    let secret = "SYNTH_SECRET_RECEIPT_VAL_5432";
    for (bytes, code, case) in [
        (
            format!("{{\"schema\": \"{secret}\"}}").into_bytes(),
            exit::SCHEMA,
            "unsupported schema value",
        ),
        (
            format!(
                "{{\"schema\":\"mdkg.export.receipt.v1\",\"{secret}\":1,\"head\":\"{}\",\"tree_digest\":\"{}\"}}",
                world.head,
                "a".repeat(64)
            )
            .into_bytes(),
            exit::INVALID,
            "unknown key",
        ),
        (
            format!("{{\"schema\": \"mdkg.export.receipt.v1\", \"head\": [\"{secret}\"]}}")
                .into_bytes(),
            exit::INVALID,
            "wrong type value",
        ),
        (
            format!("{{ broken {secret}").into_bytes(),
            exit::INVALID,
            "syntax error",
        ),
    ] {
        std::fs::write(&world.receipt, &bytes).unwrap();
        let message = world.export_check_refused(code, case);
        assert!(
            !message.contains(secret),
            "{case}: receipt error leaked raw input: {message}"
        );
    }
}

/// F5: a receipt-valid export whose paths exceed Linux PATH_MAX (each component
/// within NAME_MAX and depth <= MAX_DEPTH) must materialize into the private
/// snapshot and scan without failing with ENAMETOOLONG (exit 19).
#[test]
fn export_check_receipt_scans_long_paths_exceeding_path_max() {
    use std::io::Write as _;

    let world = World::new();
    let rules = world.pinned_export();

    // 24 folders * 200 bytes + separators + leaf = 4832 bytes > 4096 (PATH_MAX),
    // depth 25 <= MAX_DEPTH (64), every component 200 <= NAME_MAX (255).
    let segments: Vec<String> = (0..24)
        .map(|i| format!("d{i:02}_{}", "a".repeat(196)))
        .collect();
    let leaf = "deep.txt";
    let rel_len = segments.iter().map(|s| s.len() + 1).sum::<usize>() + leaf.len();
    assert!(rel_len > 4096, "test path must exceed PATH_MAX: {rel_len}");
    assert!(segments.len() < export_receipt::MAX_DEPTH);

    let mut held = vec![rustix::fs::openat(CWD, &world.dir, FOLDER, Mode::empty()).unwrap()];
    for seg in &segments {
        let parent = held.last().unwrap();
        rustix::fs::mkdirat(parent, seg.as_str(), Mode::RWXU).unwrap();
        let next = rustix::fs::openat(parent, seg.as_str(), FOLDER, Mode::empty()).unwrap();
        held.push(next);
    }
    let write_deep = |bytes: &[u8]| {
        let parent = held.last().unwrap();
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(parent, leaf, flags, Mode::RUSR | Mode::WUSR).unwrap();
        std::fs::File::from(fd).write_all(bytes).unwrap();
    };

    // 1. Clean long-path export passes receipt verification and policy scan.
    write_deep(b"clean deep file\n");
    world.receipt_for(&world.head);
    let checked = world.export_check(Some(&rules)).unwrap();
    assert_eq!(checked.head, world.head);
    let digest = export_receipt::digest(&world.dir, &Limits::default()).unwrap();
    assert_eq!(checked.digested, digest);

    // 2. A private leak inside the >PATH_MAX file is materialized and caught.
    write_deep(b"leaked Zorblax content\n");
    world.receipt_for(&world.head);
    let Err(Failure::Gate(message)) = world.export_check(Some(&rules)) else {
        panic!("private leak inside >PATH_MAX file was not detected");
    };
    assert!(message.contains("leaks.found"), "{message}");

    // Clean up descriptor-relatively so no platform hits PATH_MAX on drop.
    rustix::fs::unlinkat(held.last().unwrap(), leaf, AtFlags::empty()).unwrap();
    for seg in segments.iter().rev() {
        held.pop();
        rustix::fs::unlinkat(held.last().unwrap(), seg.as_str(), AtFlags::REMOVEDIR).unwrap();
    }
}

/// F6: receipt v1 hashes regular files only, while the private scanner also
/// inspects empty directory names. Adding, removing, or renaming an empty
/// directory during the scan keeps the regular-file digest equal and must
/// fail closed with exit 17 (CHANGED).
#[test]
fn export_check_refuses_empty_directory_drift_during_scan() {
    let world = World::new();
    let rules = world.pinned_export();
    let env = |name: &str| world.vars.get(name).cloned();
    let args = receipted::Args {
        dir: &world.dir,
        receipt: &world.receipt,
    };

    // 1. Empty directory renamed to a forbidden private name during scan -> exit 17.
    std::fs::create_dir(world.dir.join("placeholder")).unwrap();
    world.receipt_for(&world.head);
    assert!(
        world.export_check(Some(&rules)).is_ok(),
        "unchanged clean empty directory must pass"
    );
    let digest_before = export_receipt::digest(&world.dir, &Limits::default()).unwrap();
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |verified_dir| {
        let outcome = crate::export::scan::check_with_rules(verified_dir, Some(&rules));
        assert!(outcome.is_ok(), "snapshot with benign folder should pass");
        std::fs::rename(live.join("placeholder"), live.join("zorblax")).unwrap();
        outcome
    });
    assert_eq!(
        export_receipt::digest(&world.dir, &Limits::default()).unwrap(),
        digest_before,
        "regular-file digest stays equal after empty-directory rename"
    );
    let Err(Failure::Exit(code, message)) = result else {
        panic!("empty-directory rename during scan was not refused: {result:?}");
    };
    assert_eq!(code, exit::CHANGED, "{message}");
    assert!(
        message.contains("directory inventory"),
        "expected directory inventory drift diagnostic: {message}"
    );

    // 2. Empty directory with forbidden name added during scan -> exit 17.
    let rules = world.pinned_export();
    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |verified_dir| {
        let outcome = crate::export::scan::check_with_rules(verified_dir, Some(&rules));
        std::fs::create_dir(live.join("zorblax")).unwrap();
        outcome
    });
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "added empty directory during scan must exit 17: {result:?}"
    );

    // 3. Empty directory with forbidden name present at snapshot (caught by
    //    private scanner) and removed during scan -> post-scan exit 17 overrides finding.
    let rules = world.pinned_export();
    std::fs::create_dir(world.dir.join("zorblax")).unwrap();
    world.receipt_for(&world.head);
    let Err(Failure::Gate(message)) = world.export_check(Some(&rules)) else {
        panic!("unchanged empty directory with forbidden name must fail gate");
    };
    assert!(message.contains("leaks.found"), "{message}");

    let live = world.dir.clone();
    let result = receipted::run(&world.outer, &args, &env, |verified_dir| {
        let outcome = crate::export::scan::check_with_rules(verified_dir, Some(&rules));
        assert!(outcome.is_err(), "snapshot scan must flag forbidden folder");
        std::fs::remove_dir(live.join("zorblax")).unwrap();
        outcome
    });
    assert!(
        matches!(result, Err(Failure::Exit(exit::CHANGED, _))),
        "removed empty directory during scan must override finding and exit 17: {result:?}"
    );
}
