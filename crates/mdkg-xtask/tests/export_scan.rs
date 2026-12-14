//! Recorded corpus and negative fixtures for this repository's public-export
//! content policy (`mdkg-xtask export-check` / `mdkg_xtask::export::scan`).
//!
//! Each case records the expected verdict (0 = pass, 2 = refuse) as static data
//! covering home folders and their two placeholders, personal email addresses
//! inside and outside `THIRD_PARTY_NOTICES.md` license blocks, local Markdown
//! links and strict Markdown review refusals, internal node IDs in provenance
//! paths and the allowed example, opaque/pinned binaries, and diagnostic PII
//! redaction.
//!
//! Text resembling a leak is assembled from fragments so this test file itself
//! passes the public-export scanner cleanly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use mdkg_xtask::export::scan::{check, findings};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mdkg-export-scan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A corpus case: files (path, fragments), symlinks (path, target fragments),
/// and the recorded expected verdict (0 = pass, 2 = refuse).
struct Case {
    name: &'static str,
    expected_exit: i32,
    files: &'static [(&'static str, &'static [&'static str])],
    links: &'static [(&'static str, &'static [&'static str])],
}

/// Base files present in every case: the single allowed example and a valid
/// local link target.
const BASE: &[(&str, &[&str])] = &[
    ("schemas/node.json", &["{\"example\": \"(`task-4`)\"}\n"]),
    ("docs/guide.md", &["# Guide\n\nText.\n"]),
];

const CASES: &[Case] = &[
    Case {
        name: "clean",
        expected_exit: 0,
        files: &[(
            "README.md",
            &["# T\n\nSee [the guide](docs/guide.md) and [top](#t).\n"],
        )],
        links: &[],
    },
    Case {
        name: "link-to-dropped",
        expected_exit: 2,
        files: &[(
            "README.md",
            &["# T\n\nSee [gone](docs/public-export.md).\n"],
        )],
        links: &[],
    },
    Case {
        name: "link-escapes",
        expected_exit: 2,
        files: &[("docs/a.md", &["Up: [out](../../outside.md)\n"])],
        links: &[],
    },
    Case {
        name: "reference-missing",
        expected_exit: 2,
        files: &[("README.md", &["See [x][r].\n\n[r]: missing.md\n"])],
        links: &[],
    },
    Case {
        name: "html-href-missing",
        expected_exit: 2,
        files: &[("README.md", &["Text <a href=\"missing.md\">x</a> more.\n"])],
        links: &[],
    },
    Case {
        name: "image-missing",
        expected_exit: 2,
        files: &[("README.md", &["![logo](img/logo.png)\n"])],
        links: &[],
    },
    Case {
        name: "links-in-code",
        expected_exit: 0,
        files: &[(
            "README.md",
            &["Use `[x](missing.md)` here.\n\n```\n[y](missing.md)\n```\n\n    [z](missing.md)\n"],
        )],
        links: &[],
    },
    Case {
        name: "raw-html-block",
        expected_exit: 2,
        files: &[("README.md", &["<div>\nhi\n</div>\n"])],
        links: &[],
    },
    Case {
        name: "external-links",
        expected_exit: 0,
        files: &[(
            "README.md",
            &["[a](https://example.com/x) [b](mailto:x) [c](//host/y) [d](#d)\n"],
        )],
        links: &[],
    },
    Case {
        name: "angle-and-title",
        expected_exit: 0,
        files: &[(
            "README.md",
            &["[a](<docs/guide.md> \"Guide\") [b](docs/guide.md#text 'T')\n"],
        )],
        links: &[],
    },
    Case {
        name: "percent-encoded",
        expected_exit: 0,
        files: &[
            ("README.md", &["[a](docs/my%20guide.md)\n"]),
            ("docs/my guide.md", &["x\n"]),
        ],
        links: &[],
    },
    Case {
        name: "tab-continuation",
        expected_exit: 2,
        files: &[("README.md", &["A paragraph\n\tcontinued with a tab.\n"])],
        links: &[],
    },
    Case {
        name: "id-in-manifest",
        expected_exit: 2,
        files: &[("Cargo.toml", &["# see task", "-12\n[workspace]\n"])],
        links: &[],
    },
    Case {
        name: "uuid-id-in-spec",
        expected_exit: 2,
        files: &[(
            "spec/x.qnt",
            &["// task", "-0192f3a4-0000-7000-8000-00000000a001\n"],
        )],
        links: &[],
    },
    Case {
        name: "id-in-source",
        expected_exit: 0,
        files: &[("crates/x/src/lib.rs", &["// see task", "-12\n"])],
        links: &[],
    },
    Case {
        name: "id-in-crate-manifest",
        expected_exit: 2,
        files: &[("crates/x/Cargo.toml", &["# (`edd", "-6`)\n"])],
        links: &[],
    },
    Case {
        name: "home-folder",
        expected_exit: 2,
        files: &[("docs/a.md", &["Path: /Us", "ers/alice/notes\n"])],
        links: &[],
    },
    Case {
        name: "home-placeholders",
        expected_exit: 0,
        files: &[(
            "docs/a.md",
            &["Brew at /home/linuxbrew/.linuxbrew/bin; home: \"/Users/u/x\"\n"],
        )],
        links: &[],
    },
    Case {
        name: "runner-home",
        expected_exit: 2,
        files: &[("crates/x/src/lib.rs", &["// cd /ho", "me/runner/work\n"])],
        links: &[],
    },
    Case {
        name: "personal-address",
        expected_exit: 2,
        files: &[("README.md", &["Mail someone", "@", "gmail.com\n"])],
        links: &[],
    },
    Case {
        name: "license-address",
        expected_exit: 0,
        files: &[(
            "THIRD_PARTY_NOTICES.md",
            &[
                "<a id=\"notice-0123456789ab\"></a>\n### 0123456789ab: LICENSE\n\n",
                "Carried by: fixture 1.0.0.\n\n```text\nCopyright <license.author",
                "@",
                "gmail.com>\n```\n",
            ],
        )],
        links: &[],
    },
    Case {
        name: "address-after-license",
        expected_exit: 2,
        files: &[(
            "THIRD_PARTY_NOTICES.md",
            &[
                "<a id=\"notice-0123456789ab\"></a>\n### 0123456789ab: LICENSE\n\n",
                "Carried by: fixture 1.0.0.\n\n```text\nCopyright\n```\nContact <a",
                "@",
                "gmail.com>\n",
            ],
        )],
        links: &[],
    },
    Case {
        name: "link-target-home",
        expected_exit: 2,
        files: &[],
        links: &[("docs/link", &["/Us", "ers/alice/private"])],
    },
    Case {
        name: "conformance-handle",
        expected_exit: 0,
        files: &[(
            "conformance/cases/c1/.mdkg/work/n.md",
            &["Depends on [t](task", "-12).\n"],
        )],
        links: &[],
    },
];

fn write_case(root: &Path, case: &Case) {
    for (path, text) in BASE.iter().chain(case.files) {
        let at = root.join(path);
        std::fs::create_dir_all(at.parent().expect("parent folder")).expect("create folder");
        std::fs::write(at, text.concat()).expect("write file");
    }
    for (path, target) in case.links {
        let at = root.join(path);
        std::fs::create_dir_all(at.parent().expect("parent folder")).expect("create folder");
        std::os::unix::fs::symlink(target.concat(), at).expect("create symlink");
    }
}

fn base_tree(name: &str) -> Scratch {
    let dir = Scratch::new(name);
    write_case(
        dir.path(),
        &Case {
            name: "base",
            expected_exit: 0,
            files: &[],
            links: &[],
        },
    );
    dir
}

#[test]
fn recorded_export_policy_corpus_matches_expected_verdicts() {
    for case in CASES {
        let dir = Scratch::new(case.name);
        write_case(dir.path(), case);
        let scanned = check(dir.path(), None);
        assert_eq!(
            scanned.is_err(),
            case.expected_exit == 2,
            "{}: expected exit {}; got {scanned:?}",
            case.name,
            case.expected_exit
        );
    }
}

#[test]
fn unused_allowed_example_is_refused() {
    let dir = Scratch::new("unused-example");
    std::fs::write(dir.path().join("README.md"), "# Title\n").expect("write file");
    let refused = check(dir.path(), None).expect_err("missing allowed example");
    assert!(refused.contains("matched nothing"), "{refused}");
}

#[test]
fn broken_link_and_pii_findings_redact_sensitive_text() {
    let dir = base_tree("redact-pii");
    let email = ["fixture", "@", "gmail.com"].concat();
    let home = ["/Us", "ers/alice/secret.md"].concat();
    let input = format!("# Notes\nContact {email}. [other](<{home}>)\n");
    std::fs::write(dir.path().join("notes.md"), input).expect("write notes");
    let refused = check(dir.path(), None).expect_err("must refuse");
    assert!(
        refused.contains("notes.md:2: broken local link"),
        "{refused}"
    );
    assert!(
        refused.contains("notes.md:2: personal email address"),
        "{refused}"
    );
    assert!(
        refused.contains("notes.md:2: personal home folder"),
        "{refused}"
    );
    assert!(!refused.contains(&email), "leaked email: {refused}");
    assert!(!refused.contains("alice"), "leaked home user: {refused}");
}

#[test]
fn opaque_and_pinned_files_are_refused_unless_pinned_and_regular() {
    let opaque =
        |rel: &str| format!("{rel}: binary or non-UTF-8 file requires an exact export exception");
    let empty_pins = BTreeMap::new();
    for (rel, bytes) in [
        ("blob.bin", b"\0secret".to_vec()),
        (
            "late.txt",
            [b"text".as_slice(), &[b' '; 9000], b"\0"].concat(),
        ),
        ("notes.txt", b"invalid\xff\n".to_vec()),
    ] {
        let dir = base_tree(rel);
        std::fs::write(dir.path().join(rel), bytes).expect("write opaque");
        // Both explicit empty pin map and absent pin map (`None`) refuse opaque files.
        assert_eq!(
            findings(dir.path(), Some(&empty_pins)),
            [opaque(rel)],
            "{rel} (empty map)"
        );
        assert_eq!(findings(dir.path(), None), [opaque(rel)], "{rel} (None)");
    }

    let pinned_path = "data/fixture.bin";
    let pinned_bytes = [0x30_u8, 0x82, 0x00, 0x01];
    let mut pins = BTreeMap::new();
    pins.insert(
        pinned_path.to_owned(),
        "0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
    );

    let dir = base_tree("pinned-mismatch");
    std::fs::create_dir_all(dir.path().join("data")).expect("mkdir");
    std::fs::write(dir.path().join(pinned_path), pinned_bytes).expect("write");
    assert_eq!(
        findings(dir.path(), Some(&pins)),
        [format!(
            "{pinned_path}: pinned binary does not match its SHA-256"
        )]
    );

    let dir = base_tree("pinned-dir");
    std::fs::create_dir_all(dir.path().join(pinned_path)).expect("mkdir");
    assert_eq!(
        findings(dir.path(), Some(&pins)),
        [format!(
            "{pinned_path}: pinned binary must be a regular file"
        )]
    );

    let dir = base_tree("pinned-link");
    std::fs::create_dir_all(dir.path().join("data")).expect("mkdir");
    std::os::unix::fs::symlink("../docs/guide.md", dir.path().join(pinned_path)).expect("symlink");
    assert_eq!(
        findings(dir.path(), Some(&pins)),
        [format!(
            "{pinned_path}: pinned binary must be a regular file"
        )]
    );
}

#[test]
fn cli_export_check_runs_content_policy_and_optional_private_rules() {
    let xtask = env!("CARGO_BIN_EXE_mdkg-xtask");
    let dir = base_tree("cli-e2e");
    std::fs::write(dir.path().join("NOTICE"), "Copyright (c) 2026 Zorblax\n").expect("write");
    std::fs::write(
        dir.path().join("README.md"),
        "See [guide](docs/guide.md).\n",
    )
    .expect("write");

    let rules_dir = Scratch::new("cli-rules");
    let rules_file = rules_dir.path().join("rules.toml");
    std::fs::write(
        &rules_file,
        r#"
[[rule]]
id = "synthetic-name"
kind = "exact"
pattern = "zorblax"
case_insensitive = true
normalize_escapes = true

[[allow]]
path = "NOTICE"
text = "Copyright (c) 2026 Zorblax"
reason = "fixture copyright"
owner = "fixture"
"#,
    )
    .expect("write rules");

    // Clean tree passes both content-only and rules-backed `export-check`.
    let pass_plain = Command::new(xtask)
        .args(["export-check"])
        .arg(dir.path())
        .output()
        .expect("run export-check");
    assert!(pass_plain.status.success(), "{pass_plain:?}");

    let pass_rules = Command::new(xtask)
        .args(["export-check", "--rules"])
        .arg(&rules_file)
        .arg(dir.path())
        .output()
        .expect("run export-check --rules");
    assert!(pass_rules.status.success(), "{pass_rules:?}");

    // Planted broken link fails content policy.
    std::fs::write(
        dir.path().join("README.md"),
        "See [missing](docs/nope.md).\n",
    )
    .expect("write");
    let fail_link = Command::new(xtask)
        .args(["export-check"])
        .arg(dir.path())
        .output()
        .expect("run export-check");
    assert_eq!(fail_link.status.code(), Some(1), "{fail_link:?}");
    let stderr = String::from_utf8_lossy(&fail_link.stderr);
    assert!(stderr.contains("broken local link"), "{stderr}");

    // Restore link, plant a private-rule match -> fails with `--rules`.
    std::fs::write(
        dir.path().join("README.md"),
        "See [guide](docs/guide.md) by linkedZorblax.\n",
    )
    .expect("write");
    let fail_rule = Command::new(xtask)
        .args(["export-check", "--rules"])
        .arg(&rules_file)
        .arg(dir.path())
        .output()
        .expect("run export-check --rules");
    assert_eq!(fail_rule.status.code(), Some(1), "{fail_rule:?}");
    let stderr = String::from_utf8_lossy(&fail_rule.stderr);
    assert!(stderr.contains("leaks.found"), "{stderr}");

    // Standalone `export-check` without `--rules` refuses unpinned opaque files.
    std::fs::write(
        dir.path().join("README.md"),
        "See [guide](docs/guide.md).\n",
    )
    .expect("write");
    std::fs::write(dir.path().join("opaque.bin"), b"\x00\xff\xfe").expect("write opaque");
    let fail_opaque = Command::new(xtask)
        .args(["export-check"])
        .arg(dir.path())
        .output()
        .expect("run export-check on opaque file");
    assert_eq!(fail_opaque.status.code(), Some(1), "{fail_opaque:?}");
    let stderr = String::from_utf8_lossy(&fail_opaque.stderr);
    assert!(
        stderr.contains("opaque.bin: binary or non-UTF-8 file requires an exact export exception"),
        "{stderr}"
    );
}

#[test]
fn notice_indented_closing_fence_does_not_hide_subsequent_prose_email() {
    let email = ["leaked.prose", "@", "gmail.com"].concat();
    for closer in ["  ```\n", "   ```\n", "````\n", "```   \n"] {
        let dir = base_tree("notice-fence-boundary");
        let notices = format!(
            "<a id=\"notice-0123456789ab\"></a>\n### 0123456789ab: LICENSE\n\n\
             Carried by: fixture 1.0.0.\n\n```text\nCopyright notice\n{closer}\
             Prose contact <{email}>.\n```\n"
        );
        std::fs::write(dir.path().join("THIRD_PARTY_NOTICES.md"), notices).expect("write notices");
        let refused = check(dir.path(), None).expect_err(&format!(
            "indented/non-generated closer {closer:?} must not hide email in following prose"
        ));
        assert!(
            refused.contains("THIRD_PARTY_NOTICES.md:")
                && refused.contains("personal email address"),
            "{closer:?}: {refused}"
        );
        assert!(!refused.contains(&email), "leaked email: {refused}");
    }
}

#[test]
fn markdown_links_stay_inside_fd_walked_inventory() {
    // 1. Link into `.git/HEAD` is refused even when `.git/HEAD` exists on disk.
    let dir = base_tree("link-dot-git");
    std::fs::create_dir_all(dir.path().join(".git")).expect("mkdir .git");
    std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
    std::fs::write(dir.path().join("README.md"), "See [head](.git/HEAD).\n").expect("write");
    let refused = check(dir.path(), None).expect_err("link into .git must fail");
    assert!(
        refused.contains("README.md:1: broken local link"),
        "{refused}"
    );

    // 2. Symlink pointing into `.git/HEAD` is refused.
    let dir = base_tree("link-symlink-git");
    std::fs::create_dir_all(dir.path().join(".git")).expect("mkdir .git");
    std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
    std::os::unix::fs::symlink("../.git/HEAD", dir.path().join("docs/head.md")).expect("symlink");
    std::fs::write(dir.path().join("README.md"), "See [head](docs/head.md).\n").expect("write");
    let refused = check(dir.path(), None).expect_err("symlink into .git must fail");
    assert!(
        refused.contains("README.md:1: broken local link"),
        "{refused}"
    );

    // 3. Symlink escaping the export root (relative or absolute) to a real outside file is refused.
    let outside = Scratch::new("link-outside-target");
    let outside_file = outside.path().join("secret.md");
    std::fs::write(&outside_file, "# Outside\n").expect("write outside");
    for (name, target) in [
        ("rel-escape", "../../outside-secret.md".to_owned()),
        ("abs-escape", outside_file.display().to_string()),
    ] {
        let dir = base_tree(name);
        std::os::unix::fs::symlink(&target, dir.path().join("docs/escape.md")).expect("symlink");
        std::fs::write(dir.path().join("README.md"), "See [x](docs/escape.md).\n").expect("write");
        let refused = check(dir.path(), None).expect_err(name);
        assert!(
            refused.contains("README.md:1: broken local link"),
            "{name}: {refused}"
        );
    }

    // 4. Symlink loop is refused without hanging.
    let dir = base_tree("link-loop");
    std::os::unix::fs::symlink("loop_b.md", dir.path().join("docs/loop_a.md")).expect("symlink a");
    std::os::unix::fs::symlink("loop_a.md", dir.path().join("docs/loop_b.md")).expect("symlink b");
    std::fs::write(
        dir.path().join("README.md"),
        "See [loop](docs/loop_a.md).\n",
    )
    .expect("write");
    let refused = check(dir.path(), None).expect_err("symlink loop must fail");
    assert!(
        refused.contains("README.md:1: broken local link"),
        "{refused}"
    );

    // 5. Leading-slash absolute link is refused even when the relative path exists.
    let dir = base_tree("link-leading-slash");
    std::fs::write(dir.path().join("README.md"), "See [g](/docs/guide.md).\n").expect("write");
    let refused = check(dir.path(), None).expect_err("leading-slash link must fail");
    assert!(
        refused.contains("README.md:1: broken local link"),
        "{refused}"
    );

    // 6. Valid relative in-export symlink resolves cleanly against the inventory.
    let dir = base_tree("link-valid-symlink");
    std::os::unix::fs::symlink("guide.md", dir.path().join("docs/alias.md")).expect("symlink");
    std::fs::write(dir.path().join("README.md"), "See [g](docs/alias.md).\n").expect("write");
    assert_eq!(check(dir.path(), None), Ok(()));
}

#[test]
fn broken_local_link_diagnostic_omits_raw_destination_and_query_secrets() {
    let dir = base_tree("omit-link-dest");
    let secret = ["tok", "_", "0123456789abcdef"].concat();
    let dest = format!("docs/missing.md?auth={secret}");
    std::fs::write(
        dir.path().join("README.md"),
        format!("# Docs\nSee [bad]({dest}).\n"),
    )
    .expect("write");
    let refused = check(dir.path(), None).expect_err("broken link must fail");
    assert!(
        refused.contains("README.md:2: broken local link; target must be a shipped file"),
        "{refused}"
    );
    assert!(
        !refused.contains("missing.md"),
        "diagnostic leaked raw link path: {refused}"
    );
    assert!(
        !refused.contains(&secret),
        "diagnostic leaked query secret: {refused}"
    );
}

/// A checkout of this repository's shape at `top`, holding `files`,
/// committed in process (no git started); returns HEAD.
fn fixture_checkout(top: &Path, files: &[(&str, &[u8])]) -> String {
    use std::os::fd::AsFd as _;
    for (path, bytes) in files {
        let at = top.join(path);
        std::fs::create_dir_all(at.parent().expect("parent folder")).expect("create folder");
        std::fs::write(at, bytes).expect("write file");
    }
    let fd = std::fs::File::open(top).expect("open the checkout");
    let mut fresh = mdkg_git::commit::fresh::init(top, fd.as_fd()).expect("init");
    let mut sorted: Vec<&str> = files.iter().map(|(path, _)| *path).collect();
    sorted.sort_unstable();
    for path in sorted {
        let full = top.join(path);
        let stat = rustix::fs::lstat(&full).expect("stat");
        let bytes = std::fs::read(&full).expect("read");
        fresh
            .add(path.as_bytes(), false, &bytes, &stat)
            .expect("stage");
    }
    let ident = mdkg_git::plumbing::Ident {
        name: "Fixture".into(),
        email: "fixture@example.invalid".into(),
        offset_minutes: 0,
        reflog_seconds: None,
    };
    fresh
        .commit(&ident, 1_750_000_000, "fixture\n")
        .expect("commit")
}

#[test]
fn cli_export_check_receipt_form_checks_a_pinned_export_with_the_heads_rules() {
    use mdkg_api::export_receipt::{Limits, Receipt, digest};
    let xtask = env!("CARGO_BIN_EXE_mdkg-xtask");
    let pinned: &[u8] = b"\x30\x82\x00\x01\xff";
    let sha: String = <sha2::Sha256 as sha2::Digest>::digest(pinned)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let rules = format!(
        "[[rule]]\nid = \"synthetic\"\nkind = \"exact\"\npattern = \"zorblax\"\ncase_insensitive = true\nnormalize_escapes = true\n\n[[binary_fixture]]\npath = \"data/fixture.bin\"\nsha256 = \"{sha}\"\nreason = \"fixture\"\n"
    );
    let world = Scratch::new("cli-receipt");
    let outer = world.path().join("o");
    let head = fixture_checkout(
        &outer,
        &[
            ("crates/mdkg-xtask/Cargo.toml", b"[package]\n"),
            ("scripts/rules.toml", rules.as_bytes()),
        ],
    );
    let export = world.path().join("x");
    write_case(
        &export,
        &Case {
            name: "pinned",
            expected_exit: 0,
            files: &[("README.md", &["See [guide](docs/guide.md).\n"])],
            links: &[],
        },
    );
    std::fs::create_dir_all(export.join("data")).expect("mkdir");
    std::fs::write(export.join("data/fixture.bin"), pinned).expect("write pinned");
    let profile = world.path().join("machine.json");
    std::fs::write(&profile, "{}").expect("write profile");
    let receipt = world.path().join("receipt.json");
    let tree = digest(&export, &Limits::default()).expect("digest");
    let json = Receipt::new(&head, &tree.hex).expect("receipt").to_json();
    std::fs::write(&receipt, json).expect("write receipt");
    let run = |args: &[&std::ffi::OsStr]| {
        Command::new(xtask)
            .current_dir(&outer)
            .env("MDKG_MACHINE_PROFILE", &profile)
            .arg("export-check")
            .args(args)
            .output()
            .expect("run export-check")
    };

    // The room's line: the head's rules file, relative to the worktree.
    let passed = run(&[
        "--rules".as_ref(),
        "scripts/rules.toml".as_ref(),
        "--receipt".as_ref(),
        receipt.as_os_str(),
        export.as_os_str(),
    ]);
    assert!(passed.status.success(), "{passed:?}");
    let stdout = String::from_utf8_lossy(&passed.stdout);
    assert!(
        stdout.contains(&head) && stdout.contains(&tree.hex),
        "{stdout}"
    );

    // The public export alone refuses the pinned binary.
    let alone = run(&[
        "--receipt".as_ref(),
        receipt.as_os_str(),
        export.as_os_str(),
    ]);
    assert_eq!(alone.status.code(), Some(1), "{alone:?}");
    let stderr = String::from_utf8_lossy(&alone.stderr);
    assert!(
        stderr.contains("data/fixture.bin: binary or non-UTF-8"),
        "{stderr}"
    );

    // A missing receipt is refused before any scan (exit 10), and the
    // form without OUT is a usage error.
    let missing = world.path().join("none.json");
    let refused = run(&[
        "--rules".as_ref(),
        "scripts/rules.toml".as_ref(),
        "--receipt".as_ref(),
        missing.as_os_str(),
        export.as_os_str(),
    ]);
    assert_eq!(refused.status.code(), Some(10), "{refused:?}");
    let usage = run(&["--receipt".as_ref(), receipt.as_os_str()]);
    assert_eq!(usage.status.code(), Some(2), "{usage:?}");
}

/// Runs `cmd` with a timeout so a FIFO open that blocks fails the test cleanly
/// instead of hanging the suite.
fn run_with_timeout(mut cmd: Command, timeout: std::time::Duration) -> std::process::Output {
    use std::io::Read as _;
    use std::process::Stdio;
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn export-check");
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            panic!("command blocked past {timeout:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut stderr);
    }
    std::process::Output {
        status,
        stdout,
        stderr,
    }
}

#[test]
fn cli_export_check_receipt_validates_receipt_and_head_before_rules_and_rejects_special_rules() {
    use mdkg_api::export_receipt::{Limits, Receipt, digest};
    let xtask = env!("CARGO_BIN_EXE_mdkg-xtask");
    let world = Scratch::new("cli-receipt-f1");
    let outer = world.path().join("o");
    let valid_rules = "[[rule]]\nid = \"synthetic\"\nkind = \"exact\"\npattern = \"zorblax\"\ncase_insensitive = true\nnormalize_escapes = true\n";
    let head = fixture_checkout(
        &outer,
        &[
            ("crates/mdkg-xtask/Cargo.toml", b"[package]\n"),
            ("scripts/rules.toml", valid_rules.as_bytes()),
        ],
    );
    let export = world.path().join("x");
    write_case(
        &export,
        &Case {
            name: "clean",
            expected_exit: 0,
            files: &[("README.md", &["See [guide](docs/guide.md).\n"])],
            links: &[],
        },
    );
    let profile = world.path().join("machine.json");
    std::fs::write(&profile, "{}").expect("write profile");
    let receipt = world.path().join("receipt.json");
    let tree = digest(&export, &Limits::default()).expect("digest");
    std::fs::write(
        &receipt,
        Receipt::new(&head, &tree.hex).expect("receipt").to_json(),
    )
    .expect("write receipt");

    let broken_rules = world.path().join("broken.toml");
    std::fs::write(&broken_rules, "not valid toml = [\n").expect("write broken");
    let missing_rules = world.path().join("missing.toml");
    let fifo_rules = world.path().join("rules.fifo");
    let made = Command::new("mkfifo")
        .arg(&fifo_rules)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo failed");
    let link_rules = world.path().join("rules.link");
    std::os::unix::fs::symlink(outer.join("scripts/rules.toml"), &link_rules).expect("symlink");
    let oversized_rules = world.path().join("oversized.toml");
    std::fs::write(&oversized_rules, vec![b'#'; (1 << 20) + 64]).expect("write oversized");

    let run = |rules: &Path, rcpt: &Path| {
        let mut cmd = Command::new(xtask);
        cmd.current_dir(&outer)
            .env("MDKG_MACHINE_PROFILE", &profile)
            .args(["export-check", "--rules"])
            .arg(rules)
            .arg("--receipt")
            .arg(rcpt)
            .arg(&export);
        run_with_timeout(cmd, std::time::Duration::from_secs(5))
    };

    // 1. Receipt refusal (exit 10, 11, 12) must beat missing/broken/FIFO rules (NOT exit 1 or hang).
    let missing_receipt = world.path().join("no-receipt.json");
    let invalid_receipt = world.path().join("bad-receipt.json");
    std::fs::write(&invalid_receipt, "{not json").expect("write invalid receipt");
    let schema_receipt = world.path().join("v2-receipt.json");
    std::fs::write(
        &schema_receipt,
        r#"{"schema":"mdkg.export.receipt.v2","anything":1}"#,
    )
    .expect("write v2 receipt");
    let wrong_head_receipt = world.path().join("wrong-head.json");
    std::fs::write(
        &wrong_head_receipt,
        Receipt::new(&"0".repeat(40), &tree.hex)
            .expect("wrong head receipt")
            .to_json(),
    )
    .expect("write wrong head");

    for (label, rules_path) in [
        ("missing rules", missing_rules.as_path()),
        ("broken rules", broken_rules.as_path()),
        ("fifo rules", fifo_rules.as_path()),
        ("symlink rules", link_rules.as_path()),
        ("oversized rules", oversized_rules.as_path()),
    ] {
        assert_eq!(
            run(rules_path, &missing_receipt).status.code(),
            Some(10),
            "{label} with missing receipt must exit 10"
        );
        assert_eq!(
            run(rules_path, &invalid_receipt).status.code(),
            Some(11),
            "{label} with invalid receipt must exit 11"
        );
        assert_eq!(
            run(rules_path, &schema_receipt).status.code(),
            Some(12),
            "{label} with unsupported schema receipt must exit 12"
        );
        assert_eq!(
            run(rules_path, &wrong_head_receipt).status.code(),
            Some(13),
            "{label} with wrong-HEAD receipt must exit 13"
        );
    }

    // 2. Dirty checkout (exit 13) must beat bad/missing/FIFO rules (NOT exit 1).
    let dirty_file = outer.join("untracked.txt");
    std::fs::write(&dirty_file, "dirty\n").expect("write dirty");
    for (label, rules_path) in [
        ("missing rules", missing_rules.as_path()),
        ("broken rules", broken_rules.as_path()),
        ("fifo rules", fifo_rules.as_path()),
    ] {
        let out = run(rules_path, &receipt);
        assert_eq!(
            out.status.code(),
            Some(13),
            "{label} on dirty checkout must exit 13: {out:?}"
        );
    }
    std::fs::remove_file(&dirty_file).expect("clean dirty");

    // 3. With valid receipt + HEAD, FIFO/symlink/oversized rules fail cleanly (exit 1) without blocking.
    for (label, rules_path, want) in [
        ("fifo", fifo_rules.as_path(), "not a regular file"),
        ("symlink", link_rules.as_path(), "symbolic link"),
        ("oversized", oversized_rules.as_path(), "over"),
    ] {
        let out = run(rules_path, &receipt);
        assert_eq!(out.status.code(), Some(1), "{label} receipted: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(want), "{label}: {stderr}");

        // Non-receipt export-check also refuses FIFO/symlink/oversized safely without blocking.
        let mut plain = Command::new(xtask);
        plain
            .current_dir(&outer)
            .args(["export-check", "--rules"])
            .arg(rules_path)
            .arg(&export);
        let plain_out = run_with_timeout(plain, std::time::Duration::from_secs(5));
        assert_eq!(
            plain_out.status.code(),
            Some(1),
            "{label} plain: {plain_out:?}"
        );
        let plain_stderr = String::from_utf8_lossy(&plain_out.stderr);
        assert!(plain_stderr.contains(want), "{label} plain: {plain_stderr}");
    }

    // 4. Committed oversized rules inside the worktree are also rejected safely.
    let big_outer = world.path().join("o-big");
    let big_bytes = vec![b'#'; (1 << 20) + 64];
    let big_head = fixture_checkout(
        &big_outer,
        &[
            ("crates/mdkg-xtask/Cargo.toml", b"[package]\n"),
            ("scripts/oversized.toml", &big_bytes),
        ],
    );
    let big_receipt = world.path().join("big-receipt.json");
    std::fs::write(
        &big_receipt,
        Receipt::new(&big_head, &tree.hex)
            .expect("big receipt")
            .to_json(),
    )
    .expect("write big receipt");
    let mut big_cmd = Command::new(xtask);
    big_cmd
        .current_dir(&big_outer)
        .env("MDKG_MACHINE_PROFILE", &profile)
        .args([
            "export-check",
            "--rules",
            "scripts/oversized.toml",
            "--receipt",
        ])
        .arg(&big_receipt)
        .arg(&export);
    let big_out = run_with_timeout(big_cmd, std::time::Duration::from_secs(5));
    assert_eq!(
        big_out.status.code(),
        Some(1),
        "committed oversized: {big_out:?}"
    );
    let big_stderr = String::from_utf8_lossy(&big_out.stderr);
    assert!(
        big_stderr.contains("leaks.rules_invalid"),
        "committed oversized: {big_stderr}"
    );
}

#[test]
fn cli_export_check_redacts_sensitive_strings_from_rules_and_receipt_parse_errors() {
    use mdkg_api::export_receipt::{Limits, Receipt, digest};
    let xtask = env!("CARGO_BIN_EXE_mdkg-xtask");
    let world = Scratch::new("cli-redact-f3");
    let outer = world.path().join("o");
    let rule_secret = "SYNTH_SECRET_RULE_TOKEN_4242";
    let receipt_secret = "SYNTH_SECRET_RECEIPT_TOKEN_8484";
    let bad_rules = format!("[[rule]]\nid = \"s\"\nkind = \"exact\"\npattern = \"{rule_secret}\n");
    let head = fixture_checkout(
        &outer,
        &[
            ("crates/mdkg-xtask/Cargo.toml", b"[package]\n"),
            ("scripts/bad-rules.toml", bad_rules.as_bytes()),
        ],
    );
    let export = world.path().join("x");
    write_case(
        &export,
        &Case {
            name: "clean",
            expected_exit: 0,
            files: &[("README.md", &["See [guide](docs/guide.md).\n"])],
            links: &[],
        },
    );
    let profile = world.path().join("machine.json");
    std::fs::write(&profile, "{}").expect("write profile");
    let receipt = world.path().join("receipt.json");
    let tree = digest(&export, &Limits::default()).expect("digest");
    std::fs::write(
        &receipt,
        Receipt::new(&head, &tree.hex).expect("receipt").to_json(),
    )
    .expect("write receipt");

    // 1. Malformed TOML rules (both receipted and plain) must NOT leak the raw TOML line.
    let receipted_bad_rules = Command::new(xtask)
        .current_dir(&outer)
        .env("MDKG_MACHINE_PROFILE", &profile)
        .args([
            "export-check",
            "--rules",
            "scripts/bad-rules.toml",
            "--receipt",
        ])
        .arg(&receipt)
        .arg(&export)
        .output()
        .expect("run receipted bad rules");
    assert_eq!(
        receipted_bad_rules.status.code(),
        Some(1),
        "{receipted_bad_rules:?}"
    );
    let stderr = String::from_utf8_lossy(&receipted_bad_rules.stderr);
    assert!(stderr.contains("not TOML at line"), "{stderr}");
    assert!(
        !stderr.contains(rule_secret),
        "receipted rules parse error leaked sensitive string: {stderr}"
    );

    let plain_bad_rules = Command::new(xtask)
        .current_dir(&outer)
        .args(["export-check", "--rules", "scripts/bad-rules.toml"])
        .arg(&export)
        .output()
        .expect("run plain bad rules");
    assert_eq!(
        plain_bad_rules.status.code(),
        Some(1),
        "{plain_bad_rules:?}"
    );
    let stderr = String::from_utf8_lossy(&plain_bad_rules.stderr);
    assert!(stderr.contains("not TOML at line"), "{stderr}");
    assert!(
        !stderr.contains(rule_secret),
        "plain rules parse error leaked sensitive string: {stderr}"
    );

    // 2. Malformed receipt JSON (unknown field, wrong type, syntax error, unsupported schema)
    //    must NOT leak raw input strings to stderr.
    for (label, content, code) in [
        (
            "unknown key",
            format!(
                "{{\"schema\":\"mdkg.export.receipt.v1\",\"{receipt_secret}\":1,\"head\":\"{head}\",\"tree_digest\":\"{}\"}}",
                tree.hex
            ),
            11,
        ),
        (
            "wrong type value",
            format!("{{\"schema\":\"mdkg.export.receipt.v1\",\"head\":[\"{receipt_secret}\"]}}"),
            11,
        ),
        (
            "syntax error",
            format!("{{\"schema\":\"mdkg.export.receipt.v1\" {receipt_secret}"),
            11,
        ),
        (
            "unsupported schema",
            format!("{{\"schema\":\"{receipt_secret}\"}}"),
            12,
        ),
    ] {
        std::fs::write(&receipt, &content).expect("write malformed receipt");
        let out = Command::new(xtask)
            .current_dir(&outer)
            .env("MDKG_MACHINE_PROFILE", &profile)
            .args(["export-check", "--receipt"])
            .arg(&receipt)
            .arg(&export)
            .output()
            .expect("run malformed receipt");
        assert_eq!(out.status.code(), Some(code), "{label}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains(receipt_secret),
            "{label}: receipt error leaked sensitive string: {stderr}"
        );
    }
}
