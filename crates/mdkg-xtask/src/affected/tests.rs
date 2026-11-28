//! The affected runner's fixture plans, captured once from check.sh's
//! inline self-test (its 25 plan cases and the expression, thread and
//! receipt cases after them).

use serde_json::{Value, json};

use super::{Plan, Report, Selection};

fn report(selected: Value, mode: &str) -> Value {
    json!({"ok": true, "data": {"mode": mode, "reasons": [], "selected": selected}})
}

fn selective(selected: Value) -> Value {
    report(selected, "selective")
}

/// The checked plan, or the refusal.
fn plan(report: &Value) -> Result<Plan, String> {
    let report: Report = serde_json::from_value(report.clone()).map_err(|e| e.to_string())?;
    report.data()?.plan()
}

fn selection(report: &Value) -> Selection {
    match plan(report) {
        Ok(Plan::Selective(selection)) => selection,
        other => panic!("not a selective plan: {other:?}"),
    }
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn empty() -> Value {
    json!({"rust": [], "rust_targets": [], "go": [], "suites": []})
}

fn grouped() -> Value {
    json!([
        "test", "-p", "core", "-p", "cli", "--lib", "--test", "smoke"
    ])
}

fn base() -> Value {
    json!(["test", "-p", "core", "-p", "cli"])
}

fn two_targets() -> Value {
    json!({"rust": ["core", "cli"], "go": [], "suites": ["platform"], "rust_targets": [
        {"package": "core", "kind": "lib", "cargo_args": grouped()},
        {"package": "cli", "kind": "test", "name": "smoke", "cargo_args": grouped()}]})
}

fn with(mut value: Value, key: &str, field: Value) -> Value {
    value[key] = field;
    value
}

fn filtered(threads: Option<&str>) -> Vec<String> {
    let mut out = args(&[
        "nextest",
        "run",
        "-p",
        "core",
        "-p",
        "cli",
        "-E",
        "binary_id(=cli::smoke) or (package(=core) & kind(lib))",
    ]);
    out.extend(threads.map(|t| format!("--test-threads={t}")));
    out.push("--no-tests=pass".into());
    out
}

fn everything() -> Vec<String> {
    args(&[
        "nextest",
        "run",
        "-p",
        "core",
        "-p",
        "cli",
        "--test-threads=4",
        "--no-tests=pass",
    ])
}

fn doctests() -> Vec<String> {
    args(&["test", "--doc", "-p", "core", "-p", "cli"])
}

fn clippy_both() -> Vec<String> {
    args(&[
        "clippy",
        "-p",
        "core",
        "-p",
        "cli",
        "--all-targets",
        "--quiet",
        "--",
        "-D",
        "warnings",
    ])
}

#[test]
fn plans_become_their_commands() {
    let four = Some("4");
    // An empty selection runs nothing.
    let none = selection(&selective(empty()));
    assert!(none.tests(four).is_empty());
    assert_eq!(none.clippy(), None);
    // Target scopes become package-qualified filters.
    assert_eq!(
        selection(&selective(two_targets())).tests(four),
        [filtered(four)]
    );
    // A whole package beside a target: a mixed filter, then doctests.
    let whole = with(
        two_targets(),
        "rust_targets",
        json!([{"package": "core", "kind": "package", "cargo_args": base()},
               {"package": "cli", "kind": "test", "name": "smoke", "cargo_args": base()}]),
    );
    let mixed = args(&[
        "nextest",
        "run",
        "-p",
        "core",
        "-p",
        "cli",
        "-E",
        "binary_id(=cli::smoke) or package(=core)",
        "--test-threads=4",
        "--no-tests=pass",
    ]);
    assert_eq!(
        selection(&selective(whole)).tests(four),
        [mixed, doctests()]
    );
    // Every package whole, or a plan with no targets: no filter.
    let all_whole = with(
        two_targets(),
        "rust_targets",
        json!([{"package": "core", "kind": "package", "cargo_args": base()},
               {"package": "cli", "kind": "package", "cargo_args": base()}]),
    );
    assert_eq!(
        selection(&selective(all_whole)).tests(four),
        [everything(), doctests()]
    );
    let legacy = json!({"rust": ["core", "cli"], "go": [], "suites": []});
    assert_eq!(
        selection(&selective(legacy.clone())).tests(four),
        [everything(), doctests()]
    );
    // A bin target is its binary id; a lib its package's lib kind.
    let bin_plan = json!({"rust": ["cli"], "go": [], "suites": [], "rust_targets": [
        {"package": "cli", "kind": "bin", "name": "mdkg",
         "cargo_args": ["test", "-p", "cli", "--bin", "mdkg"]}]});
    assert_eq!(
        selection(&selective(bin_plan)).tests(four),
        [args(&[
            "nextest",
            "run",
            "-p",
            "cli",
            "-E",
            "binary_id(=cli::bin/mdkg)",
            "--test-threads=4",
            "--no-tests=pass"
        ])]
    );
    let lib_plan = json!({"rust": ["core"], "go": [], "suites": [], "rust_targets": [
        {"package": "core", "kind": "lib", "cargo_args": ["test", "-p", "core", "--lib"]}]});
    assert_eq!(
        selection(&selective(lib_plan)).tests(four),
        [args(&[
            "nextest",
            "run",
            "-p",
            "core",
            "-E",
            "(package(=core) & kind(lib))",
            "--test-threads=4",
            "--no-tests=pass"
        ])]
    );
    // clippy lints the selected packages, lint suite or not.
    assert_eq!(
        selection(&selective(two_targets())).clippy(),
        Some(clippy_both())
    );
    let linted = with(legacy, "suites", json!(["lint"]));
    assert_eq!(selection(&selective(linted)).clippy(), Some(clippy_both()));
    // The build before the lock covers the selected packages.
    assert_eq!(
        selection(&selective(two_targets())).build(),
        Some(args(&[
            "nextest", "run", "-p", "core", "-p", "cli", "--no-run"
        ]))
    );
}

#[test]
fn refused_plans_run_nothing() {
    let tampered = with(
        two_targets(),
        "rust_targets",
        json!([{"package": "core", "kind": "lib", "cargo_args": grouped()},
               {"package": "cli", "kind": "test", "name": "smoke", "cargo_args": ["test"]}]),
    );
    let uncovered = with(
        two_targets(),
        "rust_targets",
        json!([{"package": "core", "kind": "lib", "cargo_args": grouped()}]),
    );
    let help = json!(["test", "-p", "core", "-p", "cli", "--test", "--help"]);
    let option_target = with(
        two_targets(),
        "rust_targets",
        json!([{"package": "core", "kind": "test", "name": "--help", "cargo_args": help},
               {"package": "cli", "kind": "test", "name": "--help", "cargo_args": help}]),
    );
    let outside = with(
        two_targets(),
        "rust_targets",
        json!([{"package": "other", "kind": "lib", "cargo_args": grouped()}]),
    );
    let unknown_kind = with(
        two_targets(),
        "rust_targets",
        json!([{"package": "core", "kind": "example", "cargo_args": grouped()},
               {"package": "cli", "kind": "lib", "cargo_args": grouped()}]),
    );
    for (bad, why) in [
        (json!({"ok": false}), "affected failed"),
        (
            json!({"ok": "true", "data": {"mode": "full"}}),
            "affected failed",
        ),
        (selective(tampered), "Cargo argument set"),
        (selective(uncovered), "does not cover"),
        (selective(option_target), "no name"),
        (selective(outside), "outside its package"),
        (selective(unknown_kind), "unknown target kind"),
        (
            selective(with(empty(), "go", json!(["module"]))),
            "handles Rust",
        ),
        (
            selective(json!({"rust": ["--help"], "go": [], "suites": []})),
            "Rust packages",
        ),
        (
            selective(with(empty(), "suites", json!(["lint"]))),
            "lint suite",
        ),
        (selective(with(empty(), "suites", json!([""]))), "suites"),
        (report(empty(), "partial"), "unknown mode"),
    ] {
        let refusal = plan(&bad).expect_err(why);
        assert!(refusal.contains(why), "{refusal} (want {why})");
    }
}

#[test]
fn same_named_targets_select_only_their_package() {
    // This workspace's two packages that both have a `decisions` test (and
    // mdkg-coord-sqlite a lib): a scope selects only the package it came
    // from.
    let (cli, store) = ("mdkg", "mdkg-coord-sqlite");
    let shared = json!([
        "test",
        "-p",
        cli,
        "-p",
        store,
        "--lib",
        "--test",
        "decisions"
    ]);
    let expression = |targets: Value| {
        let plan = json!({"rust": [cli, store], "go": [], "suites": [], "rust_targets": targets});
        let commands = selection(&selective(plan)).tests(Some("4"));
        let nextest = &commands[0];
        nextest[nextest.iter().position(|a| a == "-E").unwrap() + 1].clone()
    };
    let shared_plan = expression(json!([
        {"package": cli, "kind": "test", "name": "decisions", "cargo_args": shared},
        {"package": store, "kind": "lib", "cargo_args": shared}]));
    assert_eq!(
        shared_plan,
        "binary_id(=mdkg::decisions) or (package(=mdkg-coord-sqlite) & kind(lib))"
    );
    let swapped = expression(json!([
        {"package": store, "kind": "test", "name": "decisions", "cargo_args": shared},
        {"package": cli, "kind": "lib", "cargo_args": shared}]));
    assert_eq!(
        swapped,
        "(package(=mdkg) & kind(lib)) or binary_id(=mdkg-coord-sqlite::decisions)"
    );
    let both = json!(["test", "-p", cli, "-p", store]);
    let mixed = expression(json!([
        {"package": cli, "kind": "test", "name": "decisions", "cargo_args": both},
        {"package": store, "kind": "package", "cargo_args": both}]));
    assert_eq!(
        mixed,
        "binary_id(=mdkg::decisions) or package(=mdkg-coord-sqlite)"
    );
    for (chosen, other) in [
        (shared_plan, "mdkg-coord-sqlite::decisions"),
        (swapped, "mdkg::decisions"),
    ] {
        assert!(
            !chosen.contains(other) && !chosen.contains("binary("),
            "{chosen}"
        );
        assert_eq!(chosen.matches("kind(lib)").count(), 1, "{chosen}");
        assert_eq!(chosen.matches("& kind(lib)").count(), 1, "{chosen}");
    }
}

#[test]
fn threads_come_from_the_machine_or_from_nextest_toml() {
    let plan = selection(&selective(two_targets()));
    for value in ["8", "-2", "num-cpus"] {
        assert_eq!(plan.tests(Some(value)), [filtered(Some(value))]);
    }
    // Unset: no flag, so .config/nextest.toml's setting applies.
    assert_eq!(plan.tests(None), [filtered(None)]);
}

fn data(value: Value) -> super::Data {
    serde_json::from_value::<Report>(value)
        .unwrap()
        .data
        .unwrap()
}

#[test]
fn suites_this_runner_does_not_run_leave_the_run_incomplete() {
    let full = data(report(empty(), "full"));
    assert!(matches!(full.plan(), Ok(Plan::Full)));
    assert_eq!(
        full.incomplete_suites(),
        ["platform", "quint", "release", "scripts"]
    );
    for (suite, incomplete) in [
        ("quint", true),
        ("platform", true),
        ("release", true),
        ("scripts", true),
        ("workflows", false),
        ("lint", false),
    ] {
        let mut selected = empty();
        selected["suites"] = json!([suite]);
        if suite == "lint" {
            selected["rust"] = json!(["core"]);
        }
        let d = data(selective(selected));
        assert_eq!(!d.incomplete_suites().is_empty(), incomplete, "{suite}");
    }
    let paths = data(
        json!({"ok": true, "data": {"mode": "full", "selected": empty(),
        "paths": [{"selects": ["suite:quint", "suite:platform", "rust:core"]}]}}),
    );
    assert!(paths.incomplete_suites().contains(&"quint".to_owned()));
}

#[test]
fn the_plan_names_its_commits_and_notes() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let mut value = selective(empty());
    value["data"]["base"] = json!({"sha": sha});
    value["data"]["head"] = json!({"sha": sha});
    value["data"]["warnings"] = json!([{"path": "src/new.rs", "packages": ["core"]}]);
    value["data"]["main"] = json!({"rev": "main", "sha": sha, "detail": "d"});
    let d = data(value);
    assert_eq!(d.base_sha(), Ok(sha));
    assert_eq!(d.head_sha(), Ok(sha));
    let notes = d.notes(&d.plan().unwrap()).join("\n");
    assert!(
        notes.contains("src/new.rs") && notes.contains("core"),
        "{notes}"
    );
    assert!(notes.contains("affected main: "), "{notes}");
    let mut value = selective(empty());
    value["data"]["base"] = json!({"sha": "HEAD~1"});
    assert!(data(value).base_sha().is_err());
    let platform = data(selective(with(empty(), "suites", json!(["platform"]))));
    let notes = platform.notes(&platform.plan().unwrap());
    assert!(notes.iter().any(|n| n.contains("Ubuntu")), "{notes:?}");
}
