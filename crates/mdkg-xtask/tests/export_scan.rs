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
