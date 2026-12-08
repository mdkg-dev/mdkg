use super::*;

pub(super) fn clean_control_passes_leaks_and_the_gate() {
    let w = World::new("clean");
    passes(&xtask(&[
        "leaks",
        "--rules",
        &s(&w.rules),
        "--tree",
        &s(&w.tree),
        "--bin",
        &s(&w.fake),
    ]));
    let corpus = w.dir.join("corpus.json");
    std::fs::write(
        &corpus,
        r#"{"tools":[{"name":"node_new","description":"Create a node.","inputSchema":{"type":"object"}}]}"#,
    )
    .unwrap();
    passes(&xtask(&[
        "leaks",
        "--rules",
        &s(&w.rules),
        "--tree",
        &s(&w.tree),
        "--corpus",
        &s(&corpus),
    ]));
    passes(&xtask(&[
        "leaks",
        "--rules",
        &s(&w.rules),
        "--tree",
        &s(&w.tree),
        "--tree-only",
    ]));
    let receipt = w.passed();
    assert_eq!(receipt["schema"], "mdkg.release-gate.host.v1");
    assert_eq!(receipt["probe_timeout_secs"], 30);
    assert_eq!(receipt["head"], w.head.as_str());
    assert_eq!(receipt["binaries"][0]["role"], "candidate");
    assert_eq!(receipt["binaries"][0]["commit"], w.head.as_str());
    assert_eq!(receipt["binaries"][0]["version"], "9.9.9");
    let ids: Vec<&str> = receipt["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["leaks.tree", "leaks.mcp", "pin.identity"]);
    let out = w.verify(&w.head, ALL);
    passes(&out);
    assert!(String::from_utf8_lossy(&out.stderr).contains("--rules was omitted"));
    passes(&w.verify(&w.head, "pin.identity"));
}

pub(super) fn a_planted_split_name_is_rejected() {
    let mut w = World::new("clean");
    put(
        &w.tree,
        "src/greeting.rs",
        b"pub const WHO: &str = \"Zor\\nblax\";\n",
    );
    w.commit("plant a split name");
    let out = xtask(&[
        "leaks",
        "--rules",
        &s(&w.rules),
        "--tree",
        &s(&w.tree),
        "--tree-only",
    ]);
    refused(
        &out,
        "leaks.found",
        "src/greeting.rs:1: rule synthetic-name",
    );
    refused(&w.check(), "release_gate.leak", "leaks.tree");
    assert!(!w.receipt().exists(), "a failed check wrote a receipt");
}

pub(super) fn a_planted_spec_marker_in_an_mcp_schema_is_rejected() {
    let w = World::new("leaky-schema");
    let corpus = w.dir.join("tools-list.json");
    let leaky = json!({"tools": [{"name": "node_new", "inputSchema": {"type": "object"},
        "outputSchema": {"type": "object", "description": format!("Settles ({SPEC}).")}}]});
    std::fs::write(&corpus, leaky.to_string()).unwrap();
    let out = xtask(&[
        "leaks",
        "--rules",
        &s(&w.rules),
        "--tree",
        &s(&w.tree),
        "--corpus",
        &s(&corpus),
    ]);
    refused(
        &out,
        "leaks.found",
        "tools-list.json:1: rule synthetic-spec",
    );
    let out = xtask(&[
        "leaks",
        "--rules",
        &s(&w.rules),
        "--tree",
        &s(&w.tree),
        "--bin",
        &s(&w.fake),
    ]);
    refused(&out, "leaks.found", "rule synthetic-spec");
    refused(&w.check(), "release_gate.leak", "leaks.mcp");
    assert!(!w.receipt().exists(), "a failed check wrote a receipt");
}

pub(super) fn a_broken_pin_is_rejected() {
    let w = World::new("clean");
    let mut receipt = w.passed();
    receipt["cases"][2]["status"] = json!("fail");
    w.rewrite(&receipt);
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.case_failed",
        "pin.identity",
    );
    for (mode, case, detail) in [
        (
            "pin-ignores-home",
            "(i) identity in HOME/.gitconfig",
            "graph.identity_unset",
        ),
        (
            "pin-empty-commit",
            "(i) identity in HOME/.gitconfig",
            "did not persist",
        ),
        (
            "pin-ignores-global",
            "(ii) identity in GIT_CONFIG_GLOBAL",
            "graph.identity_unset",
        ),
        (
            "pin-accepts-devnull",
            "(iii) GIT_CONFIG_GLOBAL=/dev/null",
            "accepted with no identity",
        ),
    ] {
        w.mode(mode);
        let out = w.check();
        refused(&out, "release_gate.pin_failed", case);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(detail),
            "{out:?}"
        );
        assert!(!w.receipt().exists(), "a failed check wrote a receipt");
    }
}

pub(super) fn a_missing_required_case_is_rejected() {
    let w = World::new("clean");
    let mut receipt = w.passed();
    receipt["cases"]
        .as_array_mut()
        .unwrap()
        .retain(|c| c["id"] != "pin.identity");
    w.rewrite(&receipt);
    passes(&w.verify(&w.head, "leaks.tree,leaks.mcp"));
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.case_missing",
        "pin.identity",
    );
}

pub(super) fn a_changed_binary_or_a_wrong_head_is_rejected() {
    let w = World::new("clean");
    w.passed();
    refused(
        &w.verify(OTHER_HEAD, ALL),
        "release_gate.head_mismatch",
        OTHER_HEAD,
    );
    let mut bytes = std::fs::read(&w.fake).unwrap();
    bytes.extend_from_slice(b"changed");
    std::fs::write(&w.fake, bytes).unwrap();
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.binary_changed",
        "candidate",
    );
}

pub(super) fn a_malformed_receipt_is_rejected() {
    let w = World::new("clean");
    w.passed();
    let text = std::fs::read_to_string(w.receipt()).unwrap();
    let write = |t: &[u8]| std::fs::write(w.receipt(), t).unwrap();
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(text.as_bytes());
    write(&bom);
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.receipt_invalid",
        "byte-order mark",
    );
    write(
        text.replacen("\"head\"", "\"extra\": 1,\n  \"head\"", 1)
            .as_bytes(),
    );
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.receipt_invalid",
        "unknown field",
    );
    write(
        text.replacen(
            "\"head\"",
            &format!("\"head\": \"{OTHER_HEAD}\",\n  \"head\""),
            1,
        )
        .as_bytes(),
    );
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.receipt_invalid",
        "duplicate key",
    );
    let mut twice: Value = serde_json::from_str(&text).unwrap();
    let first = twice["cases"][0].clone();
    twice["cases"].as_array_mut().unwrap().push(first);
    w.rewrite(&twice);
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.duplicate_case",
        "leaks.tree",
    );
}

pub(super) fn a_binary_with_embedded_toolchain_paths_is_rejected() {
    let cargo_fixture = format!(
        "# {}\n",
        ["", "Users", "alice", ".cargo", "registry", "src", "lib.rs"].join("/")
    );
    let rustup_fixture = format!(
        "# {}\n",
        ["", "home", "bob", ".rustup", "toolchains", "1.95.0", "lib"].join("/")
    );
    for (planted, rule) in [
        (cargo_fixture.as_bytes(), "binary.embedded_cargo_path"),
        (rustup_fixture.as_bytes(), "binary.embedded_rustup_path"),
    ] {
        let w = World::new("clean");
        let mut bytes = std::fs::read(&w.fake).unwrap();
        bytes.extend_from_slice(planted);
        std::fs::write(&w.fake, bytes).unwrap();
        let out = xtask(&[
            "leaks",
            "--rules",
            &s(&w.rules),
            "--tree",
            &s(&w.tree),
            "--bin",
            &s(&w.fake),
        ]);
        refused(&out, "leaks.found", rule);
        refused(&w.check(), "release_gate.leak", rule);
        assert!(!w.receipt().exists(), "a failed check wrote a receipt");
    }
}

pub(super) fn leaks_takes_exactly_one_corpus_source() {
    let w = World::new("clean");
    let base = ["leaks", "--rules", &s(&w.rules), "--tree", &s(&w.tree)].map(|a| a.to_owned());
    let run = |extra: &[&str]| {
        let mut args: Vec<&str> = base.iter().map(String::as_str).collect();
        args.extend_from_slice(extra);
        xtask(&args)
    };
    assert_eq!(run(&[]).status.code(), Some(2));
    assert_eq!(
        run(&["--tree-only", "--bin", &s(&w.fake)]).status.code(),
        Some(2)
    );
    passes(&run(&["--tree-only"]));
}

pub(super) fn a_failed_check_leaves_no_earlier_receipt() {
    let mut w = World::new("clean");
    w.passed();
    put(
        &w.tree,
        "src/greeting.rs",
        b"pub const WHO: &str = \"Zor\\nblax\";\n",
    );
    w.commit("plant a split name");
    refused(&w.check(), "release_gate.leak", "leaks.tree");
    assert!(
        !w.receipt().exists(),
        "an earlier passing receipt survived a failed check"
    );
}

pub(super) fn verify_can_bind_the_rules_file() {
    let w = World::new("clean");
    let receipt_path = w.receipt();
    passes(
        &w.check_command(&w.fake, &receipt_path)
            .args(["--probe-timeout-secs", "45"])
            .output()
            .unwrap(),
    );
    let receipt: Value = serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
    assert_eq!(receipt["probe_timeout_secs"], 45);
    let with = |rules: &Path| {
        xtask(&[
            "release-gate",
            "verify",
            "--receipt",
            &s(&w.receipt()),
            "--expected-head",
            &w.head,
            "--required-cases",
            ALL,
            "--rules",
            &s(rules),
        ])
    };
    passes(&with(&w.rules));
    let weaker = w.dir.join("weaker.toml");
    let text = RULES
        .replace("BLOB_SHA", &sha256(BLOB))
        .replace(SPEC, "SYNTH98");
    std::fs::write(&weaker, text).unwrap();
    refused(
        &with(&weaker),
        "release_gate.rules_mismatch",
        "the receipt records",
    );
}

pub(super) fn an_out_inside_the_tree_or_naming_an_input_is_refused() {
    use std::os::unix::fs::symlink;

    let w = World::new("clean");
    for out in [w.tree.join("receipt.json"), w.rules.clone(), w.fake.clone()] {
        refused(&w.check_paths(&w.fake, &out), "release_gate.usage", "--out");
    }
    let link = w.dir.join("receipt-link");
    symlink(&w.rules, &link).unwrap();
    refused(
        &w.check_paths(&w.fake, &link),
        "release_gate.usage",
        "symbolic link",
    );
    assert!(link.is_symlink());

    let binary_alias = w.dir.join("alias-to-binary");
    symlink(&w.fake, &binary_alias).unwrap();
    refused(
        &w.check_paths(&binary_alias, &w.fake),
        "release_gate.usage",
        "names an input",
    );
    refused(
        &w.check_paths(&binary_alias, &binary_alias),
        "release_gate.usage",
        "symbolic link",
    );
    let hard = w.dir.join("rules-hardlink");
    std::fs::hard_link(&w.rules, &hard).unwrap();
    refused(
        &w.check_paths(&w.fake, &hard),
        "release_gate.usage",
        "names an input",
    );
    assert!(w.rules.is_file() && w.fake.is_file() && binary_alias.is_symlink() && hard.is_file());
}

pub(super) fn decoded_mcp_fields_are_scanned() {
    let w = World::new("clean");
    for (mode, rule) in [
        ("unicode-key", "synthetic-spec"),
        ("unicode-value", "synthetic-spec"),
        ("double-escape", "synthetic-name"),
    ] {
        w.mode(mode);
        let out = w.check();
        refused(&out, "release_gate.leak", "leaks.mcp");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(rule),
            "{out:?}"
        );
    }
}

pub(super) fn incomplete_mcp_tool_lists_are_rejected() {
    let w = World::new("clean");
    for (mode, detail) in [
        ("missing-schema", "inputSchema"),
        ("paginated", "nextCursor"),
    ] {
        w.mode(mode);
        let out = w.check();
        refused(&out, "release_gate.leak", "leaks.corpus_invalid");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(detail),
            "{out:?}"
        );
    }
}

pub(super) fn a_hanging_mcp_probe_times_out() {
    let w = World::new("hanging-mcp");
    let started = Instant::now();
    let out = w
        .check_command(&w.fake, &w.receipt())
        .args(["--probe-timeout-secs", "2"])
        .output()
        .unwrap();
    refused(
        &out,
        "release_gate.leak: leaks.mcp",
        "mcp: it didn't finish in time",
    );
    assert!(!w.receipt().exists());

    let out = xtask(&[
        "leaks",
        "--rules",
        &s(&w.rules),
        "--tree",
        &s(&w.tree),
        "--bin",
        &s(&w.fake),
        "--probe-timeout-secs",
        "2",
    ]);
    refused(
        &out,
        "leaks.corpus_invalid",
        "mcp: it didn't finish in time",
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}

pub(super) fn a_swap_during_verify_is_rejected() {
    let w = World::new("clean");
    w.passed();
    let mut replacement = std::fs::read(&w.fake).unwrap();
    replacement.extend_from_slice(b"new digest");
    let alternate = w.fake.with_file_name("replacement");
    std::fs::write(&alternate, replacement).unwrap();
    std::fs::set_permissions(&alternate, std::fs::Permissions::from_mode(0o755)).unwrap();
    w.mode("swap-on-version");
    refused(
        &w.verify(&w.head, ALL),
        "release_gate.binary_changed",
        "changed during --version",
    );
}
