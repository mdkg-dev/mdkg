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
        ("top = 1\n", "unknown key"),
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
            "neither",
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
            "unknown key",
        ),
    ];
    for (text, want) in bad {
        let err = parse(text).expect_err(text);
        assert!(err.contains(want), "{text:?}: {err}");
    }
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
    assert_eq!(found[0].surface, "QXZ-dir/file.txt (entry name)");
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
