//! The leak check's rules, matching and tree walks.

use std::fs;
use std::path::Path;

use super::rules::{Allow, Kind, Rule, normalized, parse};
use super::*;

/// Synthetic rules: a made-up name split-aware and case-blind, a made-up
/// spec citation, a prefix codeword, a pinned fixture and one exception.
const RULES: &str = r#"
[[rule]]
id = "synthetic-name"
kind = "exact"
pattern = "zorblax"
case_insensitive = true
normalize_escapes = true

[[rule]]
id = "synthetic-spec"
kind = "exact"
pattern = "SYNTH99"
case_insensitive = false
normalize_escapes = false

[[rule]]
id = "synthetic-codeword"
kind = "prefix"
pattern = "QXZ-"
case_insensitive = false
normalize_escapes = false

[[allow]]
path = "NOTICE"
text = "Copyright (c) 2026 Zorblax"
reason = "the copyright line names its holder"
owner = "synthetic-owner"

[[binary_fixture]]
path = "data/blob.bin"
sha256 = "7a9a2f1d5c2d4e4c2b0a4a1f4b2f1b5c3d4e5f60718293a4b5c6d7e8f9a0b1c2"
reason = "a fixed binary fixture"
"#;

fn rules() -> Rules {
    parse(RULES).expect("synthetic rules parse")
}

fn ids(found: &[Finding]) -> Vec<&str> {
    found.iter().map(|f| f.rule.as_str()).collect()
}

#[test]
fn the_rules_file_parses_strictly() {
    let r = rules();
    assert_eq!(r.rules.len(), 3);
    assert_eq!(r.rules[2].kind, Kind::Prefix);
    assert_eq!(r.allows.len(), 1);
    assert_eq!(r.fixtures.len(), 1);
    let rule = |extra: &str| {
        format!(
            "[[rule]]\nid = \"a\"\nkind = \"exact\"\npattern = \"p\"\ncase_insensitive = false\n\
             normalize_escapes = false\n{extra}"
        )
    };
    let bad = [
        ("", "no [[rule]]"),
        ("top = 1\n", "unknown key at line"),
        (&rule("extra = 1\n") as &str, "unknown field"),
        (
            &rule(
                "[[rule]]\nid = \"a\"\nkind = \"exact\"\npattern = \"q\"\ncase_insensitive = false\nnormalize_escapes = false\n",
            ),
            "duplicate rule id",
        ),
        (
            "[[rule]]\nid = \"a\"\nkind = \"exact\"\npattern = \"p\"\ncase_insensitive = false\n",
            "missing field",
        ),
        (
            "[[rule]]\nid = \"a\"\nkind = \"regex\"\npattern = \"p\"\ncase_insensitive = false\nnormalize_escapes = false\n",
            "kind is not \"exact\", \"prefix\" or \"substring\"",
        ),
        (
            "[[rule]]\nid = \"a\"\nkind = \"exact\"\npattern = \"\"\ncase_insensitive = false\nnormalize_escapes = false\n",
            "empty",
        ),
        (
            "[[rule]]\nid = \"a\"\nkind = \"exact\"\npattern = \"p\"\ncase_insensitive = \"no\"\nnormalize_escapes = false\n",
            "true or false",
        ),
        (
            "[[rule]]\nid = \"A\"\nkind = \"exact\"\npattern = \"p\"\ncase_insensitive = false\nnormalize_escapes = false\n",
            "lowercase",
        ),
        (
            &rule("[[allow]]\npath = \"x\"\ntext = \"t\"\nreason = \"r\"\nowner = \"\"\n"),
            "empty",
        ),
        (
            &rule("[[allow]]\npath = \"../x\"\ntext = \"t\"\nreason = \"r\"\nowner = \"o\"\n"),
            "plain relative",
        ),
        (
            &rule(
                "[[allow]]\npath = \"x\"\ntext = \"t\"\nreason = \"r\"\nowner = \"o\"\n[[allow]]\npath = \"x\"\ntext = \"t\"\nreason = \"r2\"\nowner = \"o\"\n",
            ),
            "duplicate allow",
        ),
        (
            &rule("[[binary_fixture]]\npath = \"x\"\nsha256 = \"ABC\"\nreason = \"r\"\n"),
            "64 lowercase hex",
        ),
        (
            &rule("rule = 3\n").replace("[[rule]]", "[[other]]"),
            "unknown key at line",
        ),
    ];
    for (text, want) in bad {
        let err = parse(text).expect_err(text);
        assert!(err.contains(want), "{text:?}: {err}");
    }
}

fn synthetic_rule(id: &str, kind: &str, pattern: &str, folded: bool, escapes: bool) -> String {
    format!(
        "[[rule]]\nid = \"{id}\"\nkind = \"{kind}\"\npattern = \"{pattern}\"\n\
         case_insensitive = {folded}\nnormalize_escapes = {escapes}\n"
    )
}

#[test]
fn rule_errors_name_the_rule_by_index_and_line_alone() {
    let rule =
        |id: &str, kind: &str, pattern: &str| synthetic_rule(id, kind, pattern, false, false);
    let first = rule("plain-one", "exact", "SYNTH99");
    let cases = [
        // An id with a capital letter.
        (
            [
                first.clone(),
                rule("Zorblax-Kestrel", "exact", "kestrelword"),
            ]
            .concat(),
            "[[rule]] #2 (line 7, column 1): id must be lowercase",
        ),
        // A duplicate id.
        (
            [
                first.clone(),
                rule("zorblax-kestrel", "exact", "kestrelword"),
                rule("zorblax-kestrel", "exact", "otherword"),
            ]
            .concat(),
            "[[rule]] #3 (line 13, column 1): duplicate rule id (the id of [[rule]] #2)",
        ),
        // A pattern pasted as the kind.
        (
            [
                first.clone(),
                rule("zorblax-kestrel", "kestrelword", "kestrelword"),
            ]
            .concat(),
            "[[rule]] #2 (line 7, column 1): kind is not",
        ),
        // A pattern of two lines.
        (
            [
                first.clone(),
                rule("zorblax-kestrel", "exact", "kestrel\\nword"),
            ]
            .concat(),
            "[[rule]] #2 (line 7, column 1): a pattern is one line",
        ),
        // Broken TOML on the pattern's line: the parser's own message would
        // quote the line.
        (
            [
                first.clone(),
                rule("zorblax-kestrel", "exact", "kestrelword"),
            ]
            .concat()
            .replace("pattern = \"kestrelword\"", "pattern = \"kestrelword"),
            "not TOML at line 10, column",
        ),
        // An empty field.
        (
            [first, rule("zorblax-kestrel", "exact", " ")].concat(),
            "[[rule]] #2 (line 7, column 1): pattern is empty",
        ),
    ];
    for (text, want) in cases {
        let err = parse(&text).expect_err(&text);
        assert!(err.contains(want), "{want:?}: {err}");
        for secret in ["zorblax", "kestrel", "otherword"] {
            assert!(!err.to_lowercase().contains(secret), "{err}");
        }
    }
}

#[test]
fn rules_file_errors_quote_no_text_of_the_file() {
    let plain = synthetic_rule("plain-one", "exact", "SYNTH99", false, false);
    let with_field = |field: &str| {
        let mut rule = synthetic_rule("plain-two", "exact", "otherword", false, false);
        rule.push_str(field);
        [plain.clone(), rule].concat()
    };
    let allow = |path: &str, text: &str| {
        format!("[[allow]]\npath = \"{path}\"\ntext = \"{text}\"\nreason = \"r\"\nowner = \"o\"\n")
    };
    let fixture = |path: &str, sha: &str| {
        format!("[[binary_fixture]]\npath = \"{path}\"\nsha256 = \"{sha}\"\nreason = \"r\"\n")
    };
    let sha = "0".repeat(64);
    let cases = [
        // Unknown fields named like private text: quoted, bare, dotted.
        (
            with_field("\"Zorblax Kestrel-7\" = 1\n"),
            "[[rule]] #2 (line 7, column 1): an unknown field (line 13, column 1)",
        ),
        (
            with_field("zorblax_kestrel = \"x\"\n"),
            "[[rule]] #2 (line 7, column 1): an unknown field (line 13, column 1)",
        ),
        (
            with_field("zorblax.kestrel = true\n"),
            "[[rule]] #2 (line 7, column 1): an unknown field (line 13, column 1)",
        ),
        // Unknown top-level keys and tables.
        (
            format!("\"zorblax-kestrel\" = 3\n{plain}"),
            "unknown key at line 1, column 1 (",
        ),
        (
            format!("{plain}[zorblax]\nkestrel = 1\n"),
            "unknown key at line 7, column 2 (",
        ),
        // Unknown fields in the other tables.
        (
            format!("{plain}{}\"zorblax\" = 1\n", allow("x", "t")),
            "[[allow]] #1 (line 7, column 1): an unknown field (line 12, column 1)",
        ),
        (
            format!("{plain}{}zorblax = 1\n", fixture("x", &sha)),
            "[[binary_fixture]] #1 (line 7, column 1): an unknown field (line 11, column 1)",
        ),
        // Paths that may name private files.
        (
            format!("{plain}{}", allow("../zorblax", "t")),
            "[[allow]] #1 (line 7, column 1): path isn't a plain relative path",
        ),
        (
            format!(
                "{plain}{}{}",
                allow("zorblax/kestrel", "otherword"),
                allow("zorblax/kestrel", "otherword")
            ),
            "[[allow]] #2 (line 12, column 1): duplicate allow entry (the path and text of \
             [[allow]] #1)",
        ),
        (
            format!("{plain}{}", fixture("zorblax.bin", "kestrel")),
            "[[binary_fixture]] #1 (line 7, column 1): sha256 must be",
        ),
        (
            format!(
                "{plain}{}{}",
                fixture("zorblax.bin", &sha),
                fixture("zorblax.bin", &sha)
            ),
            "[[binary_fixture]] #2 (line 11, column 1): duplicate binary fixture (the path of \
             [[binary_fixture]] #1)",
        ),
        // A syntax error inside a quoted key.
        (
            with_field("\"zorblax kestrel = 1\n"),
            "not TOML at line 13, column",
        ),
    ];
    for (text, want) in cases {
        let err = parse(&text).expect_err(&text);
        assert!(err.contains(want), "{want:?}: {err}");
        for secret in ["zorblax", "kestrel", "otherword"] {
            assert!(!err.to_lowercase().contains(secret), "{err}");
        }
    }
}

#[test]
fn a_rule_id_containing_a_pattern_is_refused_by_index_alone() {
    let rule = |id: &str, kind: &str, pattern: &str, folded: bool| {
        synthetic_rule(id, kind, pattern, folded, false)
    };
    let refused = |rules: &[String], want: &str| {
        let text = rules.concat();
        let err = parse(&text).expect_err(&text);
        assert!(err.contains(want), "{want:?}: {err}");
        for secret in ["zorblax", "kestrel", "qxz", "synth99", "zorb", "6b65"] {
            assert!(!err.to_lowercase().contains(secret), "{err}");
        }
    };
    // Each synthetic rule takes 6 lines.
    let want = |n: usize, m: usize| {
        format!(
            "[[rule]] #{n} (line {}, column 1): its id contains the pattern of \
             [[rule]] #{m} (line {}, column 1);",
            6 * n - 5,
            6 * m - 5
        )
    };
    let plain = rule("plain-one", "exact", "SYNTH99", false);
    // Another rule's pattern, the rule's own, and a case-blind prefix.
    refused(
        &[
            rule("plain-one", "exact", "zorblax", false),
            rule("zorblax-notes", "exact", "SYNTH99", false),
        ],
        &want(2, 1),
    );
    refused(
        &[plain.clone(), rule("kestrel", "exact", "kestrel", false)],
        &want(2, 2),
    );
    refused(
        &[
            plain.clone(),
            rule("qxz-seven", "exact", "ZORB", false),
            rule("other", "prefix", "QXZ-", true),
        ],
        &want(2, 3),
    );
    // Word edges don't hide a pattern inside an id.
    refused(
        &[plain.clone(), rule("zorblaxes", "exact", "zorblax", true)],
        &want(2, 2),
    );
    refused(&[rule("synth990", "exact", "SYNTH99", true)], &want(1, 1));
    // Nor does an encoding the scanner reads: hex of the pattern.
    refused(
        &[
            plain.clone(),
            synthetic_rule("note-6b65737472656c", "exact", "kestrel", false, true),
        ],
        &want(2, 2),
    );
    // Nor does case: a lowercase spelling of a case-sensitive pattern, in
    // another rule's id or in its own.
    refused(
        &[
            plain.clone(),
            rule("synth99-notes", "exact", "zorblax", false),
        ],
        &want(2, 1),
    );
    refused(&[rule("synth99", "exact", "SYNTH99", false)], &want(1, 1));
    // Nor do separators, in the id or in the pattern, in either case.
    refused(
        &[
            plain.clone(),
            rule("notes-synth-99", "exact", "zorblax", false),
        ],
        &want(2, 1),
    );
    refused(
        &[
            plain.clone(),
            rule("notes-s.y_n-th99", "exact", "zorblax", false),
        ],
        &want(2, 1),
    );
    refused(
        &[
            plain.clone(),
            rule("qxz7-notes", "exact", "zorblax", false),
            rule("other", "exact", "QX-Z 7", false),
        ],
        &want(2, 3),
    );
    // Nor does an escape view of a rule that doesn't read escapes itself.
    refused(
        &[
            plain.clone(),
            synthetic_rule("note-6b65737472656c", "exact", "KESTREL", false, false),
        ],
        &want(2, 2),
    );
    // Ids that spell no pattern in any case or spacing still parse.
    let parsed = parse(&[plain, rule("neutral-02", "exact", "zorblax", false)].concat())
        .expect("ids that spell no pattern");
    assert_eq!(parsed.rules.len(), 2);
}

#[test]
fn exact_and_prefix_respect_word_edges_and_case() {
    let r = rules();
    let hit = |text: &str| ids(&r.scan("f", None, text)).join(",");
    assert_eq!(hit("cites SYNTH99 here"), "synthetic-spec");
    assert_eq!(hit("(SYNTH99)"), "synthetic-spec");
    assert_eq!(hit("SYNTH990 XSYNTH99 synth99"), "");
    assert_eq!(hit("ZORBLAX and Zorblax"), "synthetic-name");
    assert_eq!(hit("zorblaxes"), "");
    assert_eq!(hit("QXZ-7 and QXZ-anything"), "synthetic-codeword");
    assert_eq!(hit("AQXZ-7"), "");
    // Clean controls: ordinary words, placeholders and generated ids.
    assert_eq!(
        hit("wave sync-checkout YYYY-MM-DD task-0192f3a4-0000-7000-8000-00000000a001"),
        ""
    );
    // An occurrence the word edges reject doesn't hide an overlapping one.
    let overlap = parse(
        "[[rule]]\nid = \"o\"\nkind = \"exact\"\npattern = \"a-a\"\ncase_insensitive = false\n\
         normalize_escapes = false\n",
    )
    .expect("rule");
    assert_eq!(ids(&overlap.scan("f", None, "ba-a-a")), ["o"]);
}

#[test]
fn a_split_name_is_caught_in_every_seam() {
    let r = rules();
    for text in [
        r#"let s = "Zor\nblax";"#,
        r#"let s = "zor\tbl\rax";"#,
        r#"{"description": "Zor\nblax"}"#,
        "let s = \"Zor\" + \"blax\";",
        "let s = \"Zor\"\n    \"blax\";",
        "let s = \"Zor\\\n    blax\";",
        "let s = 'Zor' + 'blax';",
        "Zor\nblax on two lines",
    ] {
        let found = r.scan("src/x.rs", Some("src/x.rs"), text);
        assert_eq!(ids(&found), ["synthetic-name"], "{text:?}");
        assert_eq!(found[0].line, 1, "{text:?}");
    }
    // A split the rule doesn't normalize stays unseen.
    assert!(r.scan("f", None, r#"SYN\nTH99"#).is_empty());
    let (view, map) = normalized("a\\nb");
    assert_eq!(view, "ab");
    assert_eq!(map, [0, 3]);
}

#[test]
fn an_exception_needs_its_exact_path_and_line() {
    let r = rules();
    let line = "Copyright (c) 2026 Zorblax";
    assert!(
        r.scan("NOTICE", Some("NOTICE"), &format!("{line}\n"))
            .is_empty()
    );
    assert_eq!(r.scan("OTHER", Some("OTHER"), line).len(), 1);
    assert_eq!(
        r.scan("NOTICE", Some("NOTICE"), "Copyright (c) 2026 Zorblax.")
            .len(),
        1
    );
    assert_eq!(r.scan("NOTICE (entry name)", None, line).len(), 1);
    let found = r.scan("NOTICE", Some("NOTICE"), &format!("{line}\nby Zorblax\n"));
    assert_eq!((found.len(), found[0].line), (1, 2));
}

#[test]
fn the_export_mode_needs_none_or_all_three_tools() {
    assert_eq!(export_mode(false, false, false), Ok(ExportMode::Public));
    assert_eq!(export_mode(true, true, true), Ok(ExportMode::Private));
    for partial in [
        (true, true, false),
        (false, false, true),
        (true, false, false),
        (false, true, true),
        (true, false, true),
        (false, true, false),
    ] {
        let err = export_mode(partial.0, partial.1, partial.2).expect_err("partial");
        assert_eq!(err, "incomplete public export tools at HEAD", "{partial:?}");
    }
    assert_eq!(EXPORT_TOOLS[1], crate::export::POLICY);
}

fn folder() -> crate::env::PrivateTmp {
    crate::env::PrivateTmp::in_temp_dir().expect("temp")
}

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, bytes).expect("write");
}

/// `git add -A` in a fixture repository.
fn add_all(root: &Path) {
    let out = std::process::Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["add", "-A"])
        .output()
        .expect("git add");
    assert!(out.status.success(), "{out:?}");
}

/// Synthetic rules pinning `bytes` at data/blob.bin.
fn pinned(bytes: &[u8]) -> Rules {
    let text = RULES.replace(
        "7a9a2f1d5c2d4e4c2b0a4a1f4b2f1b5c3d4e5f60718293a4b5c6d7e8f9a0b1c2",
        &tree::sha256_hex(bytes),
    );
    parse(&text).expect("rules")
}

#[test]
fn a_folder_walk_reads_text_pins_binaries_and_refuses_links() {
    let tmp = folder();
    let root = tmp.path.as_path();
    let blob = [0xff_u8, 0xfe, 0x00, 0x01];
    let rules = pinned(&blob);
    put(root, "README.md", b"clean words\n");
    put(root, "NOTICE", b"Copyright (c) 2026 Zorblax\n");
    put(root, "data/blob.bin", &blob);
    assert_eq!(scan_tree(&rules, root, None), Ok(()));

    put(root, "src/lib.rs", b"// cites SYNTH99\n");
    let Err(LeakError::Found(found)) = scan_tree(&rules, root, None) else {
        panic!("a planted citation passed");
    };
    assert_eq!(found[0].to_string(), "src/lib.rs:1: rule synthetic-spec");
    fs::remove_file(root.join("src/lib.rs")).expect("rm");

    put(root, "QXZ-dir/file.txt", b"clean\n");
    let Err(LeakError::Found(found)) = scan_tree(&rules, root, None) else {
        panic!("a codeword entry name passed");
    };
    assert_eq!(found[0].surface, "[redacted]/file.txt (entry name)");
    assert!(
        !found[0].to_string().contains("QXZ-"),
        "finding leaked matched entry name: {}",
        found[0]
    );
    fs::remove_dir_all(root.join("QXZ-dir")).expect("rm");

    put(root, "data/blob.bin", &[0xff, 0xfe, 0x00, 0x02]);
    let err = scan_tree(&rules, root, None).expect_err("a changed fixture passed");
    assert_eq!(err.code(), "leaks.fixture_mismatch");
    put(root, "data/blob.bin", &blob);

    put(root, "data/other.bin", &blob);
    let err = scan_tree(&rules, root, None).expect_err("an unpinned binary passed");
    assert_eq!(err.code(), "leaks.unpinned_binary");
    fs::remove_file(root.join("data/other.bin")).expect("rm");

    std::os::unix::fs::symlink("README.md", root.join("link")).expect("symlink");
    let err = scan_tree(&rules, root, None).expect_err("a link passed");
    assert_eq!(err.code(), "leaks.special_file");
}

#[test]
fn a_checkout_is_read_as_committed() {
    let tmp = folder();
    let root = tmp.path.join("repo");
    fs::create_dir_all(&root).expect("mkdir");
    let rules = pinned(b"\xff");
    crate::test_git::init(&root, "main");
    put(&root, "README.md", b"clean words\n");
    add_all(&root);
    crate::test_git::commit(&root, &["-q", "-m", "c"]);
    // Uncommitted text isn't read.
    put(&root, "README.md", b"SYNTH99 uncommitted\n");
    assert_eq!(scan_tree(&rules, &root, None), Ok(()));
    put(&root, "notes.txt", b"QXZ-1 committed\n");
    put(&root, "README.md", b"clean words\n");
    add_all(&root);
    crate::test_git::commit(&root, &["-q", "-m", "c2"]);
    let Err(LeakError::Found(found)) = scan_tree(&rules, &root, None) else {
        panic!("a committed codeword passed");
    };
    assert_eq!(ids(&found), ["synthetic-codeword"]);
    assert_eq!(found[0].surface, "notes.txt");
    // Whatever is committed ships, so a committed target/ is read too.
    fs::remove_file(root.join("notes.txt")).expect("rm");
    put(&root, "target/shipped.txt", b"SYNTH99\n");
    add_all(&root);
    crate::test_git::commit(&root, &["-q", "-m", "c3"]);
    let Err(LeakError::Found(found)) = scan_tree(&rules, &root, None) else {
        panic!("a committed target/ file passed");
    };
    assert_eq!(found[0].surface, "target/shipped.txt");
    assert_eq!(
        scan_tree_only(&rules, &root)
            .expect_err("Git metadata")
            .code(),
        "leaks.special_file"
    );
}

#[test]
fn a_corpus_file_must_be_json() {
    let tmp = folder();
    let file = tmp.path.join("corpus.json");
    fs::write(&file, "").expect("write");
    assert_eq!(
        mcp::from_file(&file).expect_err("empty").code(),
        "leaks.corpus_invalid"
    );
    fs::write(&file, "not json").expect("write");
    assert_eq!(
        mcp::from_file(&file).expect_err("text").code(),
        "leaks.corpus_invalid"
    );
    fs::write(
        &file,
        r#"{"tools":[{"name":"t","inputSchema":{"type":"object"}}]}"#,
    )
    .expect("write");
    assert!(mcp::from_file(&file).is_ok());
}

#[test]
fn server_answers_are_checked() {
    let init = r#"{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"x"}}}"#;
    let list = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"t","description":"d","inputSchema":{"type":"object","properties":{}}}]}}"#;
    assert!(mcp::answers(format!("{init}\n{list}\n")).is_ok());
    for (text, want) in [
        (format!("{init}\n"), "no answer to tools/list"),
        (format!("{list}\n"), "no answer to initialize"),
        (
            format!(
                "{init}\n{}\n",
                r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#
            ),
            "no tools",
        ),
        (
            format!(
                "{init}\n{}\n",
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-1}}"#
            ),
            "an error",
        ),
        (format!("{init}\n{list}\n{list}\n"), "twice"),
        ("garbage\n".to_owned(), "not JSON"),
    ] {
        let err = mcp::answers(text.clone()).expect_err(&text);
        assert!(err.to_string().contains(want), "{text}: {err}");
    }
}

fn multiword() -> Rules {
    let mut rules = rules();
    rules.rules.push(Rule {
        id: "synthetic-phrase".into(),
        kind: Kind::Exact,
        pattern: "word1 word2".into(),
        case_insensitive: false,
        normalize_escapes: true,
    });
    rules
}

#[test]
fn multiword_rules_match_wrapped_text() {
    let rules = multiword();
    for text in [
        "let s = \"(word1\n    word2)\";",
        "/// word1\n/// word2",
        "//! word1\n//! word2",
        "// word1\r\n // word2",
        "// word1\r // word2",
        "# word1\n  # word2",
        " * word1\n * word2",
        r#"{"description":"word1\n    word2"}"#,
        "word1  word2",
        "word1\x0bword2",
    ] {
        let found = rules.scan("input", None, &format!("start\n{text}"));
        assert_eq!(ids(&found), ["synthetic-phrase"], "{text:?}");
        assert_eq!(found[0].line, 2);
    }
}

#[test]
fn exceptions_are_bound_to_one_original_line_and_one_hit_per_rule() {
    let mut r = multiword();
    let make_allow = |text: &str| Allow {
        path: "src.rs".into(),
        text: text.into(),
        reason: "test exception".into(),
        owner: "reviewer".into(),
    };
    let found = r.scan(
        "NOTICE",
        Some("NOTICE"),
        "Copyright (c) 2026 Zorblax\nCopyright (c) 2026 Zorblax\n",
    );
    assert_eq!((found.len(), found[0].line), (1, 2));
    r.allows.push(make_allow("Zorblax and Zorblax"));
    assert_eq!(
        ids(&r.scan("src.rs", Some("src.rs"), "Zorblax and Zorblax")),
        ["synthetic-name"]
    );
    r.allows.push(make_allow("SYNTH99"));
    assert_eq!(
        ids(&r.scan("src.rs", Some("src.rs"), "// cite SYNTH99")),
        ["synthetic-spec"]
    );
    let wrapped = "  /// word1\n  /// word2";
    r.allows.push(make_allow("/// word1"));
    assert_eq!(
        ids(&r.scan("src.rs", Some("src.rs"), wrapped)),
        ["synthetic-phrase"]
    );
    r.allows.push(make_allow("/// word2"));
    assert!(r.scan("src.rs", Some("src.rs"), wrapped).is_empty());

    r.allows.push(make_allow("// word1 word2"));
    assert!(
        r.scan("src.rs", Some("src.rs"), "// word1 word2")
            .is_empty()
    );
}

#[test]
fn folder_roots_reject_links_and_scan_target() {
    let tmp = folder();
    let root = tmp.path.join("plain");
    put(&root, "target/debug/planted.txt", b"SYNTH99");
    let link = tmp.path.join("alias");
    std::os::unix::fs::symlink(&root, &link).expect("link");
    assert_eq!(
        scan_tree(&rules(), &link, None).expect_err("link").code(),
        "leaks.unreadable"
    );
    assert_eq!(
        scan_tree_only(&rules(), &link.join("."))
            .expect_err("link")
            .code(),
        "leaks.unreadable"
    );
    let Err(LeakError::Found(found)) = scan_tree(&rules(), &root, None) else {
        panic!("folder scan missed a file under target");
    };
    assert_eq!(found[0].surface, "target/debug/planted.txt");
    put(&root, "sub/.git/HEAD", b"metadata");
    assert_eq!(
        scan_tree(&rules(), &root, None)
            .expect_err("metadata")
            .code(),
        "leaks.special_file"
    );
}

#[test]
fn real_rules_detect_every_seed_and_accept_a_fresh_uuid() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let file = root.join(EXPORT_TOOLS[2]);
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            assert!(
                !root.join(EXPORT_TOOLS[0]).exists(),
                "private rules {} missing alongside {}",
                file.display(),
                EXPORT_TOOLS[0]
            );
            return;
        }
        Err(e) => panic!("could not read the private rules: {e}"),
    };
    let rules = parse(&text).expect("parse real rules");
    for rule in &rules.rules {
        let plant = |pattern: &str| {
            let hits = rules.scan("planted runtime seed", None, &format!("({pattern})"));
            assert!(
                ids(&hits).contains(&rule.id.as_str()),
                "missed rule {}",
                rule.id
            );
        };
        plant(&rule.pattern);
        if rule.normalize_escapes {
            if rule.pattern.contains(' ') {
                plant(&rule.pattern.replace(' ', r"\n  "));
            } else {
                let (at, _) = rule.pattern.char_indices().nth(1).expect("split point");
                let (first, rest) = rule.pattern.split_at(at);
                plant(&format!(r"{first}\n{rest}"));
            }
            if rule.pattern.is_ascii() && rule.pattern.len() >= 4 {
                let hex: String = rule
                    .pattern
                    .as_bytes()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                plant(&hex);
                let pct: String = rule
                    .pattern
                    .as_bytes()
                    .iter()
                    .map(|b| format!("%{b:02x}"))
                    .collect();
                plant(&pct);
                plant(&encode_b64(rule.pattern.as_bytes()));
            }
        }
        if rule.case_insensitive
            && rule.pattern.is_ascii()
            && rule.pattern.bytes().all(|b| b.is_ascii_alphabetic())
        {
            let title = format!(
                "{}{}",
                rule.pattern[..1].to_ascii_uppercase(),
                &rule.pattern[1..]
            );
            let camel = format!("linked{title}Host");
            let hits = rules.scan("planted camel seed", None, &camel);
            assert!(
                ids(&hits).contains(&rule.id.as_str()),
                "missed camelCase for rule {}",
                rule.id
            );
        }
    }

    // Encode the current 48-bit millisecond timestamp with v7 and variant bits.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock");
    let millis = format!("{:012x}", now.as_millis());
    let uuid = format!(
        "{}-{}-7000-8000-{:012x}",
        &millis[..8],
        &millis[8..],
        std::process::id()
    );
    for control in [
        "wave",
        "sync-checkout",
        "YYYY-MM-DD",
        &uuid,
        &format!("task-{uuid}"),
        &format!("dec-{uuid}"),
    ] {
        assert!(
            rules.scan("clean control", None, control).is_empty(),
            "{control}"
        );
    }
    assert_eq!(rules.allows.len(), 1);
    let allow = &rules.allows[0];
    assert_eq!(allow.path, "LICENSE");
    let license = fs::read_to_string(root.join(&allow.path)).expect("read license");
    assert!(rules.scan("LICENSE", Some("LICENSE"), &license).is_empty());
}

#[test]
fn corpus_tool_lists_require_complete_structures() {
    for (text, want) in [
        ("{}", "no tool list"),
        ("null", "no tool list"),
        (r#"{"tools":[]}"#, "no tools"),
        (r#"{"tools":[{"name":"t"}]}"#, "inputSchema"),
        (
            r#"{"tools":[{"name":"t","inputSchema":{}}]}"#,
            "inputSchema",
        ),
        (
            r#"{"tools":[{"inputSchema":{"type":"object"}}]}"#,
            "no name",
        ),
        (
            r#"{"tools":[{"name":"t","inputSchema":{"type":"object"}}],"nextCursor":"more"}"#,
            "nextCursor",
        ),
    ] {
        let error = mcp::parse(text.to_owned()).expect_err("invalid corpus");
        assert!(error.to_string().contains(want), "{error}");
        let ndjson = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{text}}}\n"
        );
        let error = mcp::parse(ndjson).expect_err("invalid RPC corpus");
        assert!(error.to_string().contains(want), "{error}");
    }
    assert!(
        mcp::parse(
            r#"{"tools":[{"name":"t","inputSchema":{"type":"object"}}],"nextCursor":null}"#.into()
        )
        .is_ok()
    );
}

#[test]
fn binary_scan_catches_embedded_toolchain_and_home_paths() {
    let mut r = rules();
    let alice_home = ["", "Users", "alice", ""].join("/");
    r.rules.push(Rule {
        id: "home-alice".into(),
        kind: Kind::Prefix,
        pattern: alice_home.clone(),
        case_insensitive: false,
        normalize_escapes: false,
    });

    // Clean remapped paths pass.
    let clean = b"\x7fELF\x00/cargo/registry/src/foo.rs\x00/rustup/toolchains/1.95.0/lib\x00/workspace/crates/mdkg/src/main.rs\x00/build/src/x.rs\x00";
    assert!(binary::scan_bytes(&r, "mdkg (binary)", clean).is_empty());

    // Embedded Cargo registry paths under macOS or Linux home roots fail.
    let cargo_mac = format!(
        "\0{}\0",
        ["", "Users", "bob", ".cargo", "registry", "src", "foo.rs"].join("/")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            cargo_mac.as_bytes()
        )),
        [binary::RULE_EMBEDDED_CARGO]
    );
    let cargo_linux = format!(
        "\0{}\0",
        ["", "home", "ci-user", ".cargo", "registry", "src", "foo.rs"].join("/")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            cargo_linux.as_bytes()
        )),
        [binary::RULE_EMBEDDED_CARGO]
    );

    // Embedded Rustup toolchain paths fail.
    let rustup_mac = format!(
        "\0{}\0",
        ["", "Users", "bob", ".rustup", "toolchains", "1.95.0", "lib"].join("/")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            rustup_mac.as_bytes()
        )),
        [binary::RULE_EMBEDDED_RUSTUP]
    );
    let rustup_linux = format!(
        "\0{}\0",
        [
            "",
            "home",
            "ci-user",
            ".rustup",
            "toolchains",
            "1.95.0",
            "lib"
        ]
        .join("/")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            rustup_linux.as_bytes()
        )),
        [binary::RULE_EMBEDDED_RUSTUP]
    );

    // Absolute-path private rules catch non-toolchain workspace paths too.
    let workspace_home = format!("\0{alice_home}git/project/src/main.rs\0");
    assert_eq!(
        named(
            &r,
            &binary::scan_bytes(&r, "mdkg (binary)", workspace_home.as_bytes())
        ),
        ["home-alice"]
    );

    // UTF-8 usernames under macOS and Linux home roots are caught.
    let utf8_mac = format!(
        "\0{}\0",
        ["", "Users", "josé", ".cargo", "registry", "src", "lib.rs"].join("/")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            utf8_mac.as_bytes()
        )),
        [binary::RULE_EMBEDDED_CARGO]
    );
    let utf8_linux = format!(
        "\0{}\0",
        ["", "home", "用户", ".rustup", "toolchains", "1.95.0"].join("/")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            utf8_linux.as_bytes()
        )),
        [binary::RULE_EMBEDDED_RUSTUP]
    );

    // Windows case variants and mixed `/` + `\` separators are caught.
    let win_case = format!(
        "\0C:{}\0",
        ["", "USERS", "Bob", ".CARGO", "registry", "src", "lib.rs"].join("\\")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            win_case.as_bytes()
        )),
        [binary::RULE_EMBEDDED_CARGO]
    );
    let win_mixed = format!(
        "\0C:/{}/{}\\{}/toolchains/1.95.0\0",
        "users", "Bob", ".rustup"
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            win_mixed.as_bytes()
        )),
        [binary::RULE_EMBEDDED_RUSTUP]
    );

    // Sibling names like `.cargo-backup` or `.rustup_old` are not falsely flagged.
    let cargo_backup = format!(
        "\0{}\0",
        ["", "Users", "bob", ".cargo-backup", "file.txt"].join("/")
    );
    assert!(
        binary::scan_bytes(&r, "mdkg (binary)", cargo_backup.as_bytes()).is_empty(),
        "sibling .cargo-backup must not trigger"
    );
    let rustup_old = format!(
        "\0{}\0",
        ["", "home", "ci-user", ".rustup_old", "file.txt"].join("/")
    );
    assert!(
        binary::scan_bytes(&r, "mdkg (binary)", rustup_old.as_bytes()).is_empty(),
        "sibling .rustup_old must not trigger"
    );

    // Spaces and apostrophes in profile usernames are caught; whitespace-only is ignored.
    let win_space = format!(
        "\0C:{}\0",
        ["", "Users", "Jane Doe", ".cargo", "registry", "src"].join("\\")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            win_space.as_bytes()
        )),
        [binary::RULE_EMBEDDED_CARGO]
    );
    let apos_user = format!(
        "\0{}\0",
        ["", "Users", "O'Connor", ".rustup", "toolchains"].join("/")
    );
    assert_eq!(
        ids(&binary::scan_bytes(
            &r,
            "mdkg (binary)",
            apos_user.as_bytes()
        )),
        [binary::RULE_EMBEDDED_RUSTUP]
    );
    let blank_user = format!(
        "\0{}\0",
        ["", "Users", "   ", ".cargo", "registry"].join("/")
    );
    assert!(binary::scan_bytes(&r, "mdkg (binary)", blank_user.as_bytes()).is_empty());

    // Configured short private path rules (< 10 bytes) are still matched.
    r.rules.push(Rule {
        id: "short-private-root".into(),
        kind: Kind::Prefix,
        pattern: "/opt/acme".into(),
        case_insensitive: false,
        normalize_escapes: false,
    });
    let found = binary::scan_bytes(&r, "mdkg (binary)", b"\x00/opt/acme\x00");
    assert_eq!(ids(&found), [format!("#{}", r.rules.len())]);
    assert_eq!(named(&r, &found), ["short-private-root"]);
}

/// Binary findings' rules, sorted, with each private rule's `#N` read back
/// as its id.
fn named<'r>(r: &'r Rules, found: &'r [Finding]) -> Vec<&'r str> {
    let mut names: Vec<&str> = found
        .iter()
        .map(|f| match f.rule.strip_prefix('#') {
            Some(n) => r.rules[n.parse::<usize>().expect("#N") - 1].id.as_str(),
            None => f.rule.as_str(),
        })
        .collect();
    names.sort_unstable();
    names
}

/// The synthetic rules plus short ones of each kind and one long one.
fn short_rules() -> Rules {
    let mut r = rules();
    for (id, kind, pattern, case_insensitive) in [
        ("short-spec", Kind::Exact, "Q7", false),
        ("unicode-fragment", Kind::Substring, "é§", false),
        ("folded-start", Kind::Exact, "kb", true),
        ("short-prefix", Kind::Prefix, "zq", false),
        ("long-name", Kind::Exact, "fixture-project", true),
        ("triple-spec", Kind::Exact, "K9Z", false),
    ] {
        r.rules.push(Rule {
            id: id.into(),
            kind,
            pattern: pattern.into(),
            case_insensitive,
            normalize_escapes: false,
        });
    }
    r
}

#[test]
fn binary_findings_name_private_rules_by_index_alone() {
    let r = short_rules();
    let found = binary::scan_bytes(&r, "candidate (binary)", b"\0the code is Q7\0");
    assert_eq!(ids(&found), ["#4"]);
    assert_eq!(found[0].to_string(), "candidate (binary):1: rule #4");
}

#[test]
fn binary_scan_matches_short_and_unicode_rules_at_either_alignment() {
    let r = short_rules();
    let hits = |text: &str, offset, encode: fn(u16) -> [u8; 2]| {
        let mut bytes = vec![0; offset];
        bytes.extend(text.encode_utf16().flat_map(encode));
        binary::scan_bytes(&r, "Zorblax/candidate (binary)", &bytes)
    };
    for encode in [u16::to_le_bytes, u16::to_be_bytes] {
        for offset in [0, 1] {
            let found = hits("run: Q7 ok\0a é§ (fixture)\0see QXZ-7 now", offset, encode);
            assert_eq!(
                named(&r, &found),
                ["short-spec", "synthetic-codeword", "unicode-fragment"]
            );
            assert!(
                found
                    .iter()
                    .all(|hit| hit.surface == "[redacted]/candidate (binary)")
            );
            assert!(hits("Q70 XQ7 AQXZ-7", offset, encode).is_empty());
            assert_eq!(
                named(&r, &hits("size: 4 Kb, ok", offset, encode)),
                ["folded-start"]
            );
            assert_eq!(
                named(&r, &hits("\0FIXTURE-PROJECT\0", offset, encode)),
                ["long-name"]
            );
            // A whole string, or one starting, holding or ending with it.
            for text in [
                "Q7",
                "Q7 is the code",
                "the code Q7 is set",
                "the code is Q7",
            ] {
                let found = hits(&format!("\0{text}\0"), offset, encode);
                assert_eq!(named(&r, &found), ["short-spec"], "{text:?}");
            }
        }
    }
}

#[test]
fn binary_scan_takes_short_rules_only_in_strings() {
    let r = short_rules();
    let scan =
        |bytes: &[u8]| named(&r, &binary::scan_bytes(&r, "candidate (binary)", bytes)).join(",");
    // A whole string at the data's edge or beside other strings.
    for bytes in [
        &b"\0Q7\0"[..],
        b"Q7",
        b"other text\0Q7\0more text\0",
        b"\0 Q7 \0",
    ] {
        assert_eq!(scan(bytes), "short-spec", "{bytes:?}");
    }
    assert_eq!(scan(b"\0Kb\0"), "folded-start");
    assert_eq!(scan(b"\0(\xc3\xa9\xc2\xa7)\0"), "unicode-fragment");
    // At a string's start or end, or inside it beside a delimiter and text.
    for bytes in [
        &b"\0Q7 is the code\0"[..],
        b"\0the code is Q7\0",
        b"\0the code:Q7!\0",
        b"\0the code\tQ7\tok\0",
        b"\0usage:\nQ7 is the code\n\0",
        b"\x01\x02some long message about Q7 in the middle of text\x03",
    ] {
        assert_eq!(scan(bytes), "short-spec", "{bytes:?}");
    }
    assert_eq!(scan(b"\0zq-prefixed text\0"), "short-prefix");
    assert_eq!(scan(b"\0text /zqx-prefixed\0"), "short-prefix");
    assert_eq!(scan(b"\0\xc3\xa9\xc2\xa7 then text\0"), "unicode-fragment");
    assert_eq!(
        scan(b"\0text [\xc3\xa9\xc2\xa7] more\0"),
        "unicode-fragment"
    );
    // A NUL beside code bytes isn't a string's end, and a run ended by
    // a code byte or made of code-like characters isn't text. A short run
    // with full NUL padding on both sides can be a zero-padded integer,
    // so the scan doesn't treat it as a whole string.
    for bytes in [
        &b"\xffQ7\0"[..],
        b"\0\0\0\0\0\0Q7\0\0\0\0\0\0",
        b"\xb5\x71\0Q7\0\xb5\xe8\x37",
        b"\x54\x1f\x05\x00Q7\x00\xb5\xe8\x37\x40",
        b"\x83Q7 is\x8b",
        b"\x8bH)D$(Q7;D$0H\x89",
        b"\x48\xb8ate<all>Q7$\x0f\x84",
        b"the code\xffQ7 and more\0",
        b"\x01\x02CODES: Q7 AND MORE\x03",
    ] {
        assert_eq!(scan(bytes), "", "{bytes:?}");
    }
    // A rule of MIN_STRING_RUN characters or more needs none of this.
    assert_eq!(scan(b"\x01fixture-project\x02"), "long-name");
}

fn scan_three_letters(bytes: &[u8]) -> Vec<Finding> {
    let rule = synthetic_rule("three-letters", "exact", "QZX", false, false);
    let r = parse(&rule).expect("synthetic rule parses");
    binary::scan_bytes(&r, "candidate (binary)", bytes)
}

#[test]
fn binary_scan_ignores_zero_padded_relocation_addends() {
    let mut bytes = Vec::new();
    for offset in [0x1000_u64, 0x1008, 0x1010] {
        bytes.extend(offset.to_le_bytes());
        bytes.extend(8_u64.to_le_bytes());
        bytes.extend_from_slice(b"QZX\0\0\0\0\0");
    }
    assert!(scan_three_letters(&bytes).is_empty());
}

#[test]
fn binary_scan_finds_short_term_in_string_table() {
    for bytes in [
        &b"before\0QZX\0after\0"[..],
        b"before\0\0\0\0QZX\0\0\0\0\0",
        b"\0\0\0\0\0QZX\0\0\0\0after\0",
    ] {
        assert_eq!(ids(&scan_three_letters(bytes)), ["#1"], "{bytes:?}");
    }
}

#[test]
fn binary_scan_finds_short_term_in_longer_string() {
    let found = scan_three_letters(b"\0\0\0\0\0A QZX 12\0\0\0\0\0");
    assert_eq!(ids(&found), ["#1"]);
}

#[test]
fn binary_scan_checks_nul_bounded_runs_by_length_and_context() {
    let r = short_rules();
    // `left` and `right` hold the units outward from each NUL; each case is
    // tried as ASCII and as UTF-16 in both orders at both alignments.
    let scans = |left: &[u16], text: &str, right: &[u16]| {
        let mut out = Vec::new();
        let mut ascii: Vec<u8> = left.iter().rev().map(|&u| u as u8).collect();
        ascii.push(0);
        ascii.extend_from_slice(text.as_bytes());
        ascii.push(0);
        ascii.extend(right.iter().map(|&u| u as u8));
        out.push(ascii);
        let units: Vec<u16> = left
            .iter()
            .rev()
            .copied()
            .chain([0])
            .chain(text.encode_utf16())
            .chain([0])
            .chain(right.iter().copied())
            .collect();
        for encode in [u16::to_le_bytes, u16::to_be_bytes] {
            for offset in [0, 1] {
                let mut bytes = vec![0xb5; offset];
                bytes.extend(units.iter().flat_map(|&u| encode(u)));
                out.push(bytes);
            }
        }
        out.into_iter()
            .map(|bytes| named(&r, &binary::scan_bytes(&r, "candidate (binary)", &bytes)).join(","))
            .collect::<Vec<_>>()
    };
    let code: &[u16] = &[0xb5, 0xe8, 0x37, 0x40];
    // A record's literal: control or NUL metadata just beyond its NULs,
    // then machine code.
    let metas: [&[u16]; 5] = [
        &[1, 2, 3, 4],
        &[3, 0, 0, 0],
        &[0, 0, 0, 5],
        &[0x1f, 0x10, 0xa0, 0xff],
        &[0, 1, 0xc3, 0x9f],
    ];
    for left in metas {
        for right in metas {
            let left: Vec<u16> = [left, code].concat();
            let right: Vec<u16> = [right, code].concat();
            for got in scans(&left, "K9Z", &right) {
                assert_eq!(got, "triple-spec", "{left:?} {right:?}");
            }
        }
    }
    // With full NUL padding, short runs can be zero-padded integers.
    // Longer ASCII strings still count even with machine code beyond them.
    // One extra unit keeps the padding full at either UTF-16 alignment.
    let padding: &[u16] = &[0; binary::NEIGHBOURHOOD + 1];
    // One side just below the threshold keeps the short string visible.
    for got in scans(&[0; binary::NEIGHBOURHOOD - 1], "1 K9Z", padding) {
        assert_eq!(got, "triple-spec");
    }
    for (text, want) in [
        ("1 K9Z", ""),
        ("(K9Z)", ""),
        ("ERR 4: Q7", "short-spec"),
        ("AAAAAAAAAA K9Z BBBBBBBBBB 0123456789", "triple-spec"),
    ] {
        for got in scans(padding, text, padding) {
            assert_eq!(got, want, "{text:?}");
        }
    }
    for (text, want) in [
        ("FOO K9Z 123", "triple-spec"),
        ("X1-K9Z-Y2", "triple-spec"),
        ("ERR 42: Q7", "short-spec"),
        ("K9Z 2024 RELEASE", "triple-spec"),
        ("CODES: Q7 AND MORE", "short-spec"),
    ] {
        for got in scans(code, text, code) {
            assert_eq!(got, want, "{text:?}");
        }
    }
    // Machine code: a shorter NUL-bounded run, or one with a non-ASCII
    // character, with code or a single control byte beyond a NUL, isn't a
    // string.
    for (left, text, right) in [
        (code, "K9Z", code),
        (code, "1 Q7", code),
        (code, "7hK9Z)", code),
        (code, "\u{3d7}K9Z\u{3d7}9ab", code),
        (&[1, 2, 3][..], "K9Z", code),
        (&[1, 0xb5][..], "K9Z", &[1, 0xb5][..]),
    ] {
        for got in scans(left, text, right) {
            assert_eq!(got, "", "{left:?} {text:?} {right:?}");
        }
    }
}

#[test]
fn binary_scan_finds_no_short_rules_in_random_bytes() {
    let r = short_rules();
    // A fixed xorshift stream: 2 MiB of bytes no compiler wrote as text.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut bytes: Vec<u8> = (0..(2 << 20) / 8)
        .flat_map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()
        })
        .collect();
    assert!(binary::scan_bytes(&r, "candidate (binary)", &bytes).is_empty());
    // The same bytes with one real string planted are caught.
    let middle = bytes.len() / 2;
    bytes.splice(middle..middle, b"\0fatal: Q7 failed\0".iter().copied());
    assert_eq!(
        named(&r, &binary::scan_bytes(&r, "candidate (binary)", &bytes)),
        ["short-spec"]
    );
}

#[test]
fn binary_scan_windows_keep_matches_and_word_edges_across_cuts() {
    let r = short_rules();
    let (window, overlap) = (binary::WINDOW, binary::OVERLAP);
    let run = |fill: &str, head: usize, middle: &str| {
        let mut text = fill.repeat(head);
        text.push_str(middle);
        text.push_str(&fill.repeat(window + 100 - text.len()));
        text
    };
    // Joined, so the export's home-folder policy doesn't flag the source.
    let cargox = ["", "Users", "bob", ".cargox", ""].join("/");
    let cargo = ["", "Users", "bob", ".cargo", ""].join("/");
    let cases = [
        // A match straddling the first window's cut is found.
        (run(".", window - 7, "fixture-project"), "long-name"),
        // A word continuing across the cut is no match there.
        (run(".", window - 15, "fixture-projectx"), ""),
        // Nor is one continuing into the second window's start.
        (run(".", window - overlap - 1, "xfixture-project"), ""),
        // A toolchain path's last directory cut by a window isn't whole.
        (run(".", window - 17, &cargox), ""),
        (run(".", window - 9, &cargo), binary::RULE_EMBEDDED_CARGO),
        // A short rule in text, its context crossing either cut, is found.
        (run("a", window - 6, " Q7 "), "short-spec"),
        (run("a", window - overlap + 3, " Q7 "), "short-spec"),
        // In a run of code-like characters, it isn't.
        (run("$", window - 6, " Q7 "), ""),
    ];
    for (text, want) in cases {
        let utf8 = text.as_bytes().to_vec();
        let utf16 = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for bytes in [utf8, utf16] {
            let found = binary::scan_bytes(&r, "candidate (binary)", &bytes);
            assert_eq!(named(&r, &found).join(","), want);
        }
    }
}

fn make_tar_header(
    name: &str,
    uid: u64,
    gid: u64,
    size: usize,
    typeflag: u8,
    uname: &str,
    gname: &str,
) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..108].copy_from_slice(b"0000644\0");
    h[108..116].copy_from_slice(format!("{uid:07o}\0").as_bytes());
    h[116..124].copy_from_slice(format!("{gid:07o}\0").as_bytes());
    h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    h[136..148].copy_from_slice(b"00000000000\0");
    h[148..156].copy_from_slice(b"        ");
    h[156] = typeflag;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[265..265 + uname.len()].copy_from_slice(uname.as_bytes());
    h[297..297 + gname.len()].copy_from_slice(gname.as_bytes());
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

fn make_tar(entries: &[([u8; 512], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (hdr, body) in entries {
        out.extend_from_slice(hdr);
        out.extend_from_slice(body);
        let rem = body.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    out
}

#[test]
fn tar_ownership_check_accepts_root_and_rejects_non_root_and_pax_leaks() {
    let clean = make_tar(&[
        (
            make_tar_header("a.txt", 0, 0, 3, b'0', "root", "root"),
            b"hi\n",
        ),
        (make_tar_header("b.txt", 0, 0, 0, b'0', "", ""), b""),
    ]);
    assert_eq!(tar_check::scan_tar_bytes("ok.tar", &clean), Ok(Vec::new()));

    // Non-zero uid/gid or non-root uname/gname are rejected.
    for (uid, gid, uname, gname) in [
        (501, 0, "root", "root"),
        (0, 20, "root", "root"),
        (0, 0, "alice", "root"),
        (0, 0, "root", "staff"),
    ] {
        let bad = make_tar(&[(
            make_tar_header("a.txt", uid, gid, 0, b'0', uname, gname),
            b"",
        )]);
        let found = tar_check::scan_tar_bytes("bad.tar", &bad).expect("parses");
        assert_eq!(
            ids(&found),
            [tar_check::RULE_NON_ROOT_OWNER],
            "{uid}:{gid} {uname}/{gname}"
        );
    }

    // PAX extended headers carrying a leaked uname are rejected even when the ustar header is 0:0.
    let pax_body = b"13 uname=bob\n";
    let pax_bad = make_tar(&[
        (
            make_tar_header("pax", 0, 0, pax_body.len(), b'x', "root", "root"),
            pax_body,
        ),
        (make_tar_header("a.txt", 0, 0, 0, b'0', "root", "root"), b""),
    ]);
    let found = tar_check::scan_tar_bytes("pax.tar", &pax_bad).expect("parses");
    assert_eq!(ids(&found), [tar_check::RULE_NON_ROOT_OWNER]);

    // PAX `x` size override: ustar header says size=0, PAX sets size=1024 with a
    // zeroed payload that would fool a naive parser into stopping early before
    // reaching a hidden non-root member.
    let pax_size_x = b"13 size=1024\n";
    let zeros_1024 = [0u8; 1024];
    let pax_x_hidden = make_tar(&[
        (
            make_tar_header("pax", 0, 0, pax_size_x.len(), b'x', "root", "root"),
            pax_size_x,
        ),
        (
            make_tar_header("big.bin", 0, 0, 0, b'0', "root", "root"),
            &zeros_1024,
        ),
        (
            make_tar_header("hidden.txt", 501, 20, 0, b'0', "alice", "staff"),
            b"",
        ),
    ]);
    let found = tar_check::scan_tar_bytes("pax-size-x.tar", &pax_x_hidden).expect("parses");
    assert_eq!(ids(&found), [tar_check::RULE_NON_ROOT_OWNER]);

    // PAX `g` global size override advances past payload to catch hidden member.
    let pax_size_g = b"12 size=512\n";
    let zeros_512 = [0u8; 512];
    let pax_g_hidden = make_tar(&[
        (
            make_tar_header("paxg", 0, 0, pax_size_g.len(), b'g', "root", "root"),
            pax_size_g,
        ),
        (
            make_tar_header("first.bin", 0, 0, 0, b'0', "root", "root"),
            &zeros_512,
        ),
        (
            make_tar_header("hidden.bin", 501, 0, 0, b'0', "alice", "root"),
            &zeros_512,
        ),
    ]);
    let found = tar_check::scan_tar_bytes("pax-size-g.tar", &pax_g_hidden).expect("parses");
    assert_eq!(ids(&found), [tar_check::RULE_NON_ROOT_OWNER]);

    // Local PAX `x` `size=` deletion overrides global `g` `size=1024` and reverts
    // to the member's fixed header size (0), catching the immediately following member.
    let pax_size_clear = b"8 size=\n";
    let pax_clear_hidden = make_tar(&[
        (
            make_tar_header("paxg", 0, 0, pax_size_x.len(), b'g', "root", "root"),
            pax_size_x,
        ),
        (
            make_tar_header("paxx", 0, 0, pax_size_clear.len(), b'x', "root", "root"),
            pax_size_clear,
        ),
        (
            make_tar_header("empty.txt", 0, 0, 0, b'0', "root", "root"),
            b"",
        ),
        (
            make_tar_header("leaked.txt", 501, 0, 0, b'0', "alice", "root"),
            &zeros_1024,
        ),
    ]);
    let found = tar_check::scan_tar_bytes("pax-size-clear.tar", &pax_clear_hidden).expect("parses");
    assert_eq!(ids(&found), [tar_check::RULE_NON_ROOT_OWNER]);

    // PAX decimal uid/gid accepts numeric zero forms (`00`, `000`) and fails closed on non-digits.
    let pax_zero_uid = b"9 uid=00\n11 gid=000\n";
    let pax_zero_ok = make_tar(&[
        (
            make_tar_header("pax", 0, 0, pax_zero_uid.len(), b'x', "root", "root"),
            pax_zero_uid,
        ),
        (make_tar_header("a.txt", 0, 0, 0, b'0', "root", "root"), b""),
    ]);
    assert_eq!(
        tar_check::scan_tar_bytes("pax-zero.tar", &pax_zero_ok),
        Ok(Vec::new())
    );

    // Malformed PAX records, empty PAX payloads, non-UTF-8 keys, and non-decimal uid/gid fail closed.
    for (tf, bad_pax, want) in [
        (b'x', b"".as_slice(), "empty PAX"),
        (b'g', b"".as_slice(), "empty PAX"),
        (b'x', b"12 uname=bob\n".as_slice(), "trailing newline"),
        (b'x', b"13 uname:bob\n".as_slice(), "missing '='"),
        (b'x', b"12 uname=bob".as_slice(), "trailing newline"),
        (b'x', b"08 =val\n".as_slice(), "invalid PAX record length"),
        (b'x', b"10 \xff\xfe=val\n".as_slice(), "non-UTF-8"),
        (b'x', b"11 uid=abc\n".as_slice(), "invalid PAX uid"),
    ] {
        let tar = make_tar(&[
            (
                make_tar_header("pax", 0, 0, bad_pax.len(), tf, "root", "root"),
                bad_pax,
            ),
            (make_tar_header("a.txt", 0, 0, 0, b'0', "root", "root"), b""),
        ]);
        let err = tar_check::scan_tar_bytes("malformed-pax.tar", &tar)
            .expect_err("malformed PAX must fail closed");
        assert_eq!(
            err.code(),
            "leaks.unreadable",
            "tf={} {bad_pax:?}",
            tf as char
        );
        assert!(
            err.to_string().contains(want),
            "tf={} {bad_pax:?}: want {want:?} in {err}",
            tf as char
        );
    }

    // Premature EOF (0 or 1 trailing zero blocks instead of 2) fails closed.
    let one_entry = make_tar(&[(make_tar_header("a.txt", 0, 0, 0, b'0', "root", "root"), b"")]);
    assert_eq!(
        tar_check::scan_tar_bytes("no-eoa.tar", &one_entry[..512])
            .expect_err("0 zero blocks must fail")
            .code(),
        "leaks.unreadable"
    );
    assert_eq!(
        tar_check::scan_tar_bytes("one-zero-eoa.tar", &one_entry[..1024])
            .expect_err("1 zero block must fail")
            .code(),
        "leaks.unreadable"
    );

    // Orphan metadata headers (`L`, `K`, `x`) at end of archive fail closed.
    for (tf, payload) in [
        (b'L', b"long-name.txt\0".as_slice()),
        (b'K', b"long-link.txt\0".as_slice()),
        (b'x', b"14 path=a.txt\n".as_slice()),
    ] {
        let orphan = make_tar(&[(
            make_tar_header("meta", 0, 0, payload.len(), tf, "root", "root"),
            payload,
        )]);
        assert_eq!(
            tar_check::scan_tar_bytes("orphan.tar", &orphan)
                .expect_err("orphan metadata header must fail")
                .code(),
            "leaks.unreadable",
            "typeflag {}",
            tf as char
        );
    }

    // Oversized GNU base-256 size field (value >= 2^64) fails closed instead of wrapping.
    let mut big_hdr = make_tar_header("huge.bin", 0, 0, 0, b'0', "root", "root");
    big_hdr[124..136].copy_from_slice(&[0x80, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0]);
    big_hdr[148..156].copy_from_slice(b"        ");
    let sum: u32 = big_hdr.iter().map(|&b| u32::from(b)).sum();
    big_hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let big_tar = make_tar(&[(big_hdr, b"")]);
    assert_eq!(
        tar_check::scan_tar_bytes("overflow.tar", &big_tar)
            .expect_err("oversized base-256 size must fail")
            .code(),
        "leaks.unreadable"
    );

    // Corrupt archives fail closed.
    assert_eq!(
        tar_check::scan_tar_bytes("bad.tar", b"not a tar")
            .expect_err("corrupt")
            .code(),
        "leaks.unreadable"
    );

    // Unpinned all-ASCII `.tar` archive must fail closed as unpinned (never scanned as text).
    let tmp = folder();
    let ascii_tar = make_tar(&[(
        make_tar_header("a.txt", 501, 20, 3, b'0', "alice", "staff"),
        b"hi\n",
    )]);
    assert!(
        std::str::from_utf8(&ascii_tar).is_ok(),
        "fixture is valid UTF-8 so text fallback would otherwise accept it"
    );
    put(&tmp.path, "data/unpinned.tar", &ascii_tar);
    assert_eq!(
        scan_tree(&rules(), &tmp.path, None)
            .expect_err("unpinned ASCII tar must fail closed")
            .code(),
        "leaks.unpinned_binary"
    );

    // Pinned fixture in the workspace passes tar ownership check end-to-end.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture_rel = "crates/mdkg-git/tests/gitparity/fixtures/repositories.tar.gz";
    let fixture_bytes = fs::read(repo_root.join(fixture_rel)).expect("read repositories.tar.gz");
    assert_eq!(
        tar_check::scan_archive(fixture_rel, &fixture_bytes),
        Ok(Vec::new())
    );
}

fn encode_b64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[test]
fn camel_case_unicode_fold_and_substring_rules_match_strict_boundaries() {
    let custom = parse(
        r#"
[[rule]]
id = "word-exact"
kind = "exact"
pattern = "kestrel"
case_insensitive = true
normalize_escapes = false

[[rule]]
id = "compound-sub"
kind = "substring"
pattern = "kestrel-host"
case_insensitive = true
normalize_escapes = false

[[rule]]
id = "word-ending-i"
kind = "exact"
pattern = "pluri"
case_insensitive = true
normalize_escapes = false
"#,
    )
    .expect("custom rules");

    let hit = |text: &str| custom.scan("f", None, text);
    // CamelCase and acronym word boundaries match.
    for positive in [
        "kestrel",
        "Kestrel",
        "KESTREL",
        "linkedKestrel",
        "kestrelHost",
        "linkedKESTRELHost",
        "KESTRELBus",
        "HTMLKestrel",
        "aKEstrel",
        "aKESTREL-HOSTx",
        "7\u{212a}E\u{17f}TREL-HO\u{17f}Tx",
        "\u{212a}estrel",
        "ke\u{17f}trel",
        "x\u{130}kestrel",
        "Plur\u{130}",
        "Plur\u{131}",
    ] {
        assert!(!hit(positive).is_empty(), "expected hit for {positive:?}");
    }
    // Embedded/non-camelCase neighbors must not match.
    for negative in [
        "kestrelbus",
        "Kestrelbus",
        "KESTRELBUS",
        "linkedKestrelbus",
        "5Kestrel",
        "kestrel5",
        "AKEstrel",
        "HTMLKESTREL",
        "KESTRELH",
        "plur\u{130}Host",
        "plur\u{131}Host",
        "linkedPlur\u{130}Host",
        "PLURIH\u{130}",
    ] {
        assert!(
            hit(negative).is_empty(),
            "unexpected hit for {negative:?}: {:?}",
            hit(negative)
        );
    }
}

#[test]
fn percent_backslash_hex_base64_and_wrapped_payloads_are_detected() {
    let custom = parse(
        r#"
[[rule]]
id = "synth-word"
kind = "exact"
pattern = "zorblax"
case_insensitive = true
normalize_escapes = true

[[rule]]
id = "synth-sub"
kind = "substring"
pattern = "zorblaxhandle"
case_insensitive = true
normalize_escapes = true
"#,
    )
    .expect("custom rules");

    let hex = "7a6f72626c6178"; // "zorblax"
    let b64 = encode_b64(b"human:zorblax"); // standard base64
    let b64_unpadded = b64.trim_end_matches('=');
    let url_b64 = encode_b64(b"\xff\xfdhuman:zorblax")
        .replace('+', "-")
        .replace('/', "_");
    let sub_b64 = encode_b64(b"xxzorblaxhandley");
    let camel_b64 = encode_b64(b"approvedByZorblax");

    for positive in [
        "%7a%6f%72%62%6c%61%78".to_owned(),
        "%257a%256f%2572%2562%256c%2561%2578".to_owned(),
        r"\x7a\x6f\x72\x62\x6c\x61\x78".to_owned(),
        r"\u007aorblax".to_owned(),
        r"\172orblax".to_owned(),
        hex.to_ascii_uppercase(),
        format!("0000000a{hex}00000005"),
        b64.clone(),
        b64_unpadded.to_owned(),
        format!("actor-{b64}"),
        format!("actor_{b64_unpadded}"),
        format!("path/{b64_unpadded}/file"),
        url_b64,
        sub_b64,
        camel_b64,
        format!("%61{}", &b64[1..]),
    ] {
        let found = custom.scan("src/x.rs", None, &positive);
        assert!(!found.is_empty(), "missed encoded input {positive:?}");
    }

    // Benign encoded words (word-continued or unrelated) must pass.
    let benign_hex = "7a6f72626c61786573"; // "zorblaxes"
    let benign_b64 = encode_b64(b"zorblaxes");
    let benign_alice = encode_b64(b"human:alice");
    for negative in [
        benign_hex.to_owned(),
        benign_b64.clone(),
        format!("actor-{benign_b64}"),
        benign_alice,
        r"\u007aorblaxes".to_owned(),
    ] {
        let found = custom.scan("src/x.rs", None, &negative);
        assert!(
            found.is_empty(),
            "false positive on benign encoded {negative:?}: {found:?}"
        );
    }

    // Wrapped 64-col and 76-col Base64 blocks: leaking fold caught on opening
    // line even without framing; benign word-completing fold passes only inside
    // explicit PEM or MIME framing.
    for width in [64, 76] {
        let lead = "ICAg".repeat((width - 12) / 4);
        let leak_block = format!("{lead}{}", encode_b64(b" zorblax."));
        let (l_left, l_right) = leak_block.split_at(width);
        let wrapped_leak = format!("intro\n{l_left}\n\t{l_right}\n");
        let found = custom.scan("wrapped.txt", None, &wrapped_leak);
        assert_eq!(ids(&found), ["synth-word"], "width {width}");
        assert_eq!(found[0].line, 2, "opening line for width {width}");

        let safe_block = format!("{lead}{}", encode_b64(b" zorblaxes."));
        let (s_left, s_right) = safe_block.split_at(width);
        let pem_safe = format!("-----BEGIN DATA-----\n{s_left}\n{s_right}\n-----END DATA-----\n");
        assert!(
            custom.scan("wrapped.pem", None, &pem_safe).is_empty(),
            "PEM benign fold false positive at width {width}"
        );
        let mime_safe = format!(
            "Content-Type: text/plain\nContent-Transfer-Encoding: base64\n\n{s_left}\n{s_right}\n"
        );
        assert!(
            custom.scan("wrapped.eml", None, &mime_safe).is_empty(),
            "MIME benign fold false positive at width {width}"
        );
    }

    // Without explicit PEM or MIME framing, an adjacent line whose decoded
    // prefix would turn row 1's standalone payload into a benign word must NOT
    // suppress row 1's finding.
    let pad_prefix = "ICAg".repeat(13); // 52 b64 chars -> 39 spaces
    let row1 = format!("{pad_prefix}{}", encode_b64(b" zorblax ")); // 64 b64 chars -> ends with " zorblax "
    let row1_tight = format!("{}{}", "ICAg".repeat(13), encode_b64(b"  zorblax")); // 64 b64 chars -> ends with "  zorblax"
    let row2_suffix = encode_b64(b"es are benign"); // starts with "es"
    assert_eq!(row1.len(), 64);
    assert_eq!(row1_tight.len(), 64);
    let unframed = format!("intro\n{row1_tight}\n{row2_suffix}\n");
    let found = custom.scan("records.txt", None, &unframed);
    assert_eq!(ids(&found), ["synth-word"]);
    assert_eq!(found[0].line, 2);

    // Digest or binary line before standalone Base64 preserves the second-line match.
    for prev in [
        format!("{}0000", "a5b0".repeat(15)),
        format!("{}a100", "a5b0".repeat(15)),
        "a100".repeat(16),
        format!("{}Li54", "/wAh".repeat(15)),
    ] {
        let after_digest = format!("{prev}\n{}", encode_b64(b"zorblax"));
        let found = custom.scan("digest.txt", None, &after_digest);
        assert_eq!(ids(&found), ["synth-word"], "{prev}");
        assert_eq!(found[0].line, 2, "{prev}");
    }
}

#[test]
fn multiline_escaped_splits_are_caught_with_exact_opening_line() {
    let r = rules();
    for payload in [
        "\"\\x7a\\x6f\" +\n\"\\x72\\x62\\x6c\\x61\\x78\"",
        "\"%7a%6f\",\n\"%72%62%6c%61%78\"",
        "\"\\u007aor\\\n    blax\"",
        "\"\\x7a\\x6f\"\n    \"\\x72\\x62\\x6c\\x61\\x78\"",
        "\"\\172\\x6f\" +\n\"rbl\"\n+\n\"ax\"",
    ] {
        let text = format!("// clean intro\nlet s = {payload};\n");
        let found = r.scan("src/x.rs", Some("src/x.rs"), &text);
        assert_eq!(ids(&found), ["synthetic-name"], "{payload:?}");
        assert_eq!(found[0].line, 2, "opening line for {payload:?}");
    }
}

#[test]
fn surface_sanitization_redacts_direct_encoded_and_cross_segment_rule_hits() {
    let mut r = rules();
    r.rules.push(Rule {
        id: "cross-seg".into(),
        kind: Kind::Substring,
        pattern: "alpha/beta".into(),
        case_insensitive: false,
        normalize_escapes: false,
    });
    let b64 = encode_b64(b"zorblax");
    let encoded_path = format!("dir/actor-{b64}.txt");
    let found = r.scan(&format!("{encoded_path} (entry name)"), None, &encoded_path);
    assert_eq!(ids(&found), ["synthetic-name"]);
    assert_eq!(found[0].surface, "dir/[redacted] (entry name)");
    assert!(!found[0].to_string().contains(&b64));

    let cross = "alpha/beta/file.txt";
    let found = r.scan(&format!("{cross} (entry name)"), None, cross);
    assert_eq!(ids(&found), ["cross-seg"]);
    assert_eq!(found[0].surface, "[redacted] (entry name)");
    assert!(!found[0].to_string().contains("alpha/beta"));
}

#[test]
fn sparse_folded_deltas_avoid_allocation_for_ordinary_utf8_and_map_shrinking_folds() {
    let (folded_plain, deltas_plain) = super::rules::build_folded("café — §1 🚀");
    assert_eq!(folded_plain, "café — §1 🚀");
    assert!(
        deltas_plain.is_empty(),
        "ordinary UTF-8 must not allocate per-byte offset tables"
    );

    let custom = parse(
        "[[rule]]\nid = \"k\"\nkind = \"exact\"\npattern = \"kestrel\"\ncase_insensitive = true\nnormalize_escapes = false\n",
    )
    .expect("rule");
    let text = "café \u{212a}e\u{17f}trel \u{130}\u{131} \u{212a}estrel";
    let folded = super::rules::Folded::new(text);
    let spans = custom.rules[0].spans_in(&folded);
    assert_eq!(spans.len(), 2);
    assert_eq!(&text[spans[0].0..spans[0].1], "\u{212a}e\u{17f}trel");
    assert_eq!(&text[spans[1].0..spans[1].1], "\u{212a}estrel");
}

#[test]
fn encoded_hits_honor_exact_line_allows_and_track_usage() {
    let tmp = folder();
    let root = tmp.path.as_path();
    let blob = [0xff_u8, 0xfe, 0x00, 0x01];
    let mut r = pinned(&blob);
    let pct_line = "encoded = \"%7a%6f%72%62%6c%61%78\"";
    let b64_line = format!("token = \"{}\"", encode_b64(b"human:zorblax"));
    let plain_and_pct = "Copyright (c) 2026 Zorblax 100%20";
    r.allows.push(Allow {
        path: "encoded.txt".into(),
        text: pct_line.into(),
        reason: "fixture allow for percent-encoded line".into(),
        owner: "fixture".into(),
    });
    r.allows.push(Allow {
        path: "encoded.txt".into(),
        text: b64_line.clone(),
        reason: "fixture allow for base64-encoded line".into(),
        owner: "fixture".into(),
    });
    r.allows.push(Allow {
        path: "plain_pct.txt".into(),
        text: plain_and_pct.into(),
        reason: "fixture allow for plain hit with unrelated percent escape".into(),
        owner: "fixture".into(),
    });

    put(root, "NOTICE", b"Copyright (c) 2026 Zorblax\n");
    put(root, "data/blob.bin", &blob);
    put(
        root,
        "encoded.txt",
        format!("{pct_line}\n{b64_line}\n").as_bytes(),
    );
    put(
        root,
        "plain_pct.txt",
        format!("{plain_and_pct}\n").as_bytes(),
    );
    // All allows (including encoded ones) are excused and marked used (not stale).
    assert!(scan_folder_strict(&r, root).is_ok());

    // A second unexcused occurrence on a different line still fails.
    put(
        root,
        "encoded.txt",
        format!("{pct_line}\n{b64_line}\n{pct_line}\n").as_bytes(),
    );
    let Err(LeakError::Found(found)) = scan_folder_strict(&r, root) else {
        panic!("second occurrence of allowed encoded line must fail");
    };
    assert_eq!(ids(&found), ["synthetic-name"]);
    assert_eq!(found[0].line, 3);

    // Two encoded hits on the same allowed line also fail (one hit per rule per allow).
    let two_hits = format!("{pct_line} {pct_line}");
    r.allows.push(Allow {
        path: "two.txt".into(),
        text: two_hits.clone(),
        reason: "fixture".into(),
        owner: "fixture".into(),
    });
    let found = r.scan("two.txt", Some("two.txt"), &two_hits);
    assert_eq!(ids(&found), ["synthetic-name"]);
}

#[test]
fn encoded_and_direct_matching_share_one_line_splitter() {
    let starts = rules::line_starts("a\rb\r\nc\nd\r");
    assert_eq!(starts, [0, 2, 5, 7, 9]);
    assert_eq!(
        rules::line_texts("a\rb\r\nc\nd\r", &starts),
        ["a\r", "b\r", "c", "d\r", ""]
    );

    // An unallowed encoded payload on the line after an allowed one is
    // refused on its own line, whatever ends the allowed line: a bare `\r`
    // must not fold it into the allowed line's exception.
    let encoded = "%7a%6f%72%62%6c%61%78";
    let mut r = rules();
    r.allows.push(Allow {
        path: "after.txt".into(),
        text: "an allowed placeholder line".into(),
        reason: "fixture".into(),
        owner: "fixture".into(),
    });
    for end in ["\r", "\r\n", "\n"] {
        let text = format!("an allowed placeholder line{end}path = \"{encoded}\"\n");
        let found = r.scan("after.txt", Some("after.txt"), &text);
        assert_eq!(ids(&found), ["synthetic-name"], "{end:?}");
        assert_eq!(found[0].line, 2, "{end:?}");
    }

    // An allowed encoded line after a bare `\r` keeps its own line number,
    // so it still matches its exception (and marks it used).
    let allowed = format!("path = \"{encoded}\"");
    let mut r = rules();
    r.allows.push(Allow {
        path: "allowed.txt".into(),
        text: allowed.clone(),
        reason: "fixture".into(),
        owner: "fixture".into(),
    });
    let at = r.allows.len() - 1;
    for end in ["\r", "\r\n", "\n"] {
        let text = format!("// clean intro{end}{allowed}\n");
        let mut used = vec![false; r.allows.len()];
        let found = r.scan_tracking("allowed.txt", Some("allowed.txt"), &text, &mut used);
        assert!(found.is_empty(), "{end:?}: {found:?}");
        assert!(used[at], "{end:?}");
        // A second, unallowed copy is still refused on its own line.
        let text = format!("// clean intro{end}{allowed}{end}{allowed}\n");
        let found = r.scan("allowed.txt", Some("allowed.txt"), &text);
        assert_eq!(ids(&found), ["synthetic-name"], "{end:?}");
        assert_eq!(found[0].line, 3, "{end:?}");
    }
}

#[test]
fn unpinned_nul_files_and_stale_allows_are_refused() {
    let tmp = folder();
    let root = tmp.path.as_path();
    let blob = [0xff_u8, 0xfe, 0x00, 0x01];
    let rules = pinned(&blob);
    put(root, "README.md", b"clean words\n");
    put(root, "data/blob.bin", &blob);

    // Missing NOTICE means the `[[allow]]` row matched nothing -> strict folder scan fails.
    let err = scan_folder_strict(&rules, root).expect_err("unused allow must fail strict scan");
    assert_eq!(err.code(), "leaks.stale_allow");
    assert!(err.to_string().contains("NOTICE"), "{err}");

    // Adding the exact allowed line satisfies strict scan.
    put(root, "NOTICE", b"Copyright (c) 2026 Zorblax\n");
    assert!(scan_folder_strict(&rules, root).is_ok());

    // Early NUL and late NUL (> 8 KiB) in otherwise-ASCII files are refused as unpinned binaries.
    for (name, bytes) in [
        ("early.bin", b"\0clean".to_vec()),
        (
            "late.txt",
            [b"clean".as_slice(), &[b' '; 9000], b"\0"].concat(),
        ),
    ] {
        put(root, name, &bytes);
        let err = scan_folder_strict(&rules, root).expect_err(name);
        assert_eq!(err.code(), "leaks.unpinned_binary", "{name}: {err}");
        fs::remove_file(root.join(name)).expect("rm");
    }
}

#[test]
fn rules_parse_errors_omit_raw_source_lines_and_input_values() {
    let secret = "SYNTH_SECRET_RULE_LINE_9876";
    let cases = [
        (
            "toml syntax",
            format!("[[rule]]\npattern = \"{secret}\n"),
            "not TOML at line",
        ),
        ("unknown top key", format!("{secret} = 1\n"), "unknown key"),
        (
            "unknown field",
            format!(
                "[[rule]]\nid = \"a\"\nkind = \"exact\"\npattern = \"p\"\ncase_insensitive = false\nnormalize_escapes = false\n{secret} = 1\n"
            ),
            "unknown field",
        ),
        (
            "bad rule id",
            format!(
                "[[rule]]\nid = \"{secret}\"\nkind = \"exact\"\npattern = \"p\"\ncase_insensitive = false\nnormalize_escapes = false\n"
            ),
            "lowercase",
        ),
        (
            "bad kind",
            format!(
                "[[rule]]\nid = \"a\"\nkind = \"{secret}\"\npattern = \"p\"\ncase_insensitive = false\nnormalize_escapes = false\n"
            ),
            "kind is not",
        ),
        (
            "bad allow path",
            format!(
                "[[rule]]\nid = \"a\"\nkind = \"exact\"\npattern = \"p\"\ncase_insensitive = false\nnormalize_escapes = false\n[[allow]]\npath = \"../{secret}\"\ntext = \"t\"\nreason = \"r\"\nowner = \"o\"\n"
            ),
            "plain relative",
        ),
    ];
    for (name, text, expected) in cases {
        let err = parse(&text).expect_err(name);
        assert!(err.contains(expected), "{name}: {err}");
        assert!(
            !err.contains(secret),
            "{name}: rules parse error leaked sensitive text: {err}"
        );
    }
}
