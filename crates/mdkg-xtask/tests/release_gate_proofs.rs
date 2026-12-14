//! The release gate's rejection proofs, through the built xtask's real
//! entry points (`xtask leaks`, `xtask release-gate check` and `verify`),
//! with synthetic rules and fixtures only. The rules, matching and strict
//! parse case by case are the library's unit tests (`leaks/tests.rs`,
//! `release_gate/tests.rs`).
//!
//! This test has its own main (no libtest). A copy of it named `mdkg` is
//! the fake candidate: it reads `fake.commit`, `fake.version` and
//! `fake.mode` beside itself, and answers `--version` as build.rs words
//! it and answers MCP as newline-delimited JSON-RPC. It commits fixture
//! config changes with Git so the pin uses the identity Git resolves for
//! each sandbox. Each failure mode changes one candidate behavior.

#![allow(
    clippy::unwrap_used,
    reason = "test code with its own main: clippy's allow-unwrap-in-tests sees no #[test] here"
)]

use std::io::{BufRead as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const XTASK: &str = env!("CARGO_BIN_EXE_mdkg-xtask");
const ALL: &str = "leaks.tree,leaks.mcp,pin.identity";
const OTHER_HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
const SPEC: &str = "SYNTH99";

/// Synthetic rules: a made-up name, split-aware and case-blind; a made-up
/// spec citation; a pinned fixture; one exact exception.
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
id = "synthetic-project"
kind = "exact"
pattern = "fixture-project"
case_insensitive = true
normalize_escapes = false

[[allow]]
path = "NOTICE"
text = "Copyright (c) 2026 Zorblax"
reason = "the copyright line names its holder"
owner = "synthetic-owner"

[[binary_fixture]]
path = "data/blob.bin"
sha256 = "BLOB_SHA"
reason = "a fixed binary fixture"
"#;

const BLOB: &[u8] = &[0xff, 0xfe, 0x00, 0x01];

#[path = "release_gate_proofs/cases.rs"]
mod cases;
use cases::*;

type Case = fn();

const CASES: &[(&str, Case)] = &[
    (
        "clean_control_passes_leaks_and_the_gate",
        clean_control_passes_leaks_and_the_gate,
    ),
    (
        "a_planted_split_name_is_rejected",
        a_planted_split_name_is_rejected,
    ),
    (
        "a_planted_spec_marker_in_an_mcp_schema_is_rejected",
        a_planted_spec_marker_in_an_mcp_schema_is_rejected,
    ),
    (
        "decoded_mcp_fields_are_scanned",
        decoded_mcp_fields_are_scanned,
    ),
    (
        "incomplete_mcp_tool_lists_are_rejected",
        incomplete_mcp_tool_lists_are_rejected,
    ),
    (
        "a_hanging_mcp_probe_times_out",
        a_hanging_mcp_probe_times_out,
    ),
    (
        "a_swap_during_verify_is_rejected",
        a_swap_during_verify_is_rejected,
    ),
    ("a_broken_pin_is_rejected", a_broken_pin_is_rejected),
    (
        "a_missing_required_case_is_rejected",
        a_missing_required_case_is_rejected,
    ),
    (
        "a_changed_binary_or_a_wrong_head_is_rejected",
        a_changed_binary_or_a_wrong_head_is_rejected,
    ),
    (
        "a_malformed_receipt_is_rejected",
        a_malformed_receipt_is_rejected,
    ),
    (
        "a_failed_check_leaves_no_earlier_receipt",
        a_failed_check_leaves_no_earlier_receipt,
    ),
    (
        "verify_can_bind_the_rules_file",
        verify_can_bind_the_rules_file,
    ),
    (
        "an_out_inside_the_tree_or_naming_an_input_is_refused",
        an_out_inside_the_tree_or_naming_an_input_is_refused,
    ),
    (
        "a_binary_with_embedded_toolchain_paths_is_rejected",
        a_binary_with_embedded_toolchain_paths_is_rejected,
    ),
    (
        "a_binary_with_a_sandboxed_cargo_home_is_rejected",
        a_binary_with_a_sandboxed_cargo_home_is_rejected,
    ),
    (
        "every_bin_role_is_scanned_not_just_the_candidate",
        every_bin_role_is_scanned_not_just_the_candidate,
    ),
    (
        "local_build_recipe_remaps_the_effective_cargo_home",
        local_build_recipe_remaps_the_effective_cargo_home,
    ),
    (
        "leaks_takes_exactly_one_corpus_source",
        leaks_takes_exactly_one_corpus_source,
    ),
];

fn main() -> ExitCode {
    let me = std::env::args_os().next().unwrap_or_default();
    if std::env::var_os("MDKG_FAKE_SELF").is_some()
        || Path::new(&me).file_name() == Some("mdkg".as_ref())
    {
        return fake();
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);
    if flag("--list") {
        if !flag("--ignored") {
            for (name, _) in CASES {
                println!("{name}: test");
            }
        }
        return ExitCode::SUCCESS;
    }
    if flag("--ignored") {
        return ExitCode::SUCCESS;
    }
    let exact = flag("--exact");
    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let chosen = CASES.iter().filter(|(name, _)| {
        filters.is_empty()
            || filters.iter().any(|f| {
                if exact {
                    name == f
                } else {
                    name.contains(f.as_str())
                }
            })
    });
    let (mut ran, mut failed) = (0, 0);
    for (name, case) in chosen {
        ran += 1;
        let started = Instant::now();
        let result = std::panic::catch_unwind(case);
        let took = started.elapsed().as_secs_f32();
        if result.is_ok() {
            println!("test {name} ... ok ({took:.1}s)");
        } else {
            failed += 1;
            println!("test {name} ... FAILED ({took:.1}s)");
        }
    }
    println!(
        "release-gate proof cases: {} passed, {failed} failed",
        ran - failed
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(101)
    }
}

// ---- The fake candidate ----

fn fake_self() -> PathBuf {
    std::env::var_os("MDKG_FAKE_SELF")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap())
}

fn beside(name: &str) -> String {
    let dir = fake_self().parent().unwrap().to_owned();
    std::fs::read_to_string(dir.join(name))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn fake() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = beside("fake.mode");
    let has = |word: &str| args.iter().any(|a| a == word);
    if args.first().map(String::as_str) == Some("--version") {
        if mode == "swap-on-version" {
            let me = fake_self();
            std::fs::rename(me.with_file_name("replacement"), &me).unwrap();
        }
        println!(
            "mdkg {} (commit {}, built 2026-12-05T00:00:00Z)",
            beside("fake.version"),
            beside("fake.commit")
        );
        return ExitCode::SUCCESS;
    }
    if has("mcp") {
        return fake_mcp(&mode);
    }
    if has("init") {
        put(Path::new("."), ".mdkg/config.json", b"{}");
        println!("{}", json!({"ok": true}));
        return ExitCode::SUCCESS;
    }
    if has("config") {
        put(
            Path::new("."),
            ".mdkg/config.json",
            br#"{"projections":["agents-md"]}"#,
        );
        return fake_commit(&mode, None);
    }
    if let Some(pin) = args
        .windows(3)
        .find(|args| args[0] == "context" && args[1] == "pin")
    {
        return fake_commit(&mode, Some(&pin[2]));
    }
    ExitCode::from(2)
}

fn fake_commit(mode: &str, pin: Option<&str>) -> ExitCode {
    let command = || {
        let mut git = Command::new("git");
        git.args(["-c", "user.useConfigOnly=true"]);
        if pin.is_some() {
            let global = std::env::var_os("GIT_CONFIG_GLOBAL");
            match mode {
                "pin-ignores-home" => {
                    let empty = fake_self().parent().unwrap().join("empty-home");
                    git.env("HOME", &empty)
                        .env("XDG_CONFIG_HOME", empty.join(".config"));
                }
                "pin-ignores-global"
                    if global.as_deref().is_some_and(|path| path != "/dev/null") =>
                {
                    git.env_remove("GIT_CONFIG_GLOBAL");
                }
                "pin-accepts-devnull"
                    if global.as_deref().is_some_and(|path| path == "/dev/null") =>
                {
                    git.env_remove("GIT_CONFIG_GLOBAL");
                }
                _ => {}
            }
        }
        git
    };
    if pin.is_some()
        && !command()
            .args(["var", "GIT_AUTHOR_IDENT"])
            .output()
            .unwrap()
            .status
            .success()
    {
        println!(
            "{}",
            json!({"ok": false, "diagnostics": [{"code": "graph.identity_unset"}]})
        );
        return ExitCode::from(1);
    }

    let mut git = command();
    git.args(["commit", "-q", "-m", "fixture config"]);
    if pin.is_some() && mode == "pin-empty-commit" {
        git.arg("--allow-empty");
    } else {
        let file = Path::new(".mdkg/config.json");
        if let Some(id) = pin {
            let mut config: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
            config["context"] = json!({"session": {"pins": [{
                "id": id, "by": "orchestrator", "since": "2026-12-05", "permanent": true
            }]}});
            std::fs::write(file, config.to_string()).unwrap();
        }
        let staged = command().arg("add").arg(file).output().unwrap();
        assert!(staged.status.success(), "{staged:?}");
        git.arg("--").arg(file);
    }
    let out = git.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    println!("{}", json!({"ok": true}));
    ExitCode::SUCCESS
}

fn fake_mcp(mode: &str) -> ExitCode {
    let schema = match mode {
        "leaky-schema" | "unicode-value" => json!({"description": format!("Settles ({SPEC}).")}),
        "unicode-key" => json!({"properties": { (SPEC): {"type": "string"} }}),
        "double-escape" => json!({"description": r"Zor\nblax"}),
        _ => json!({"description": "Settles the node."}),
    };
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let mut result = match request["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion": "2025-06-18", "serverInfo": {"name": "mdkg"}})
            }
            Some("tools/list") => json!({"tools": [{
                "name": "node_new",
                "description": "Create a node.",
                "inputSchema": {"type": "object", "properties": {}},
                "outputSchema": schema,
            }]}),
            _ => continue,
        };
        if request["method"] == "tools/list" {
            if mode == "missing-schema" {
                result["tools"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("inputSchema");
            }
            if mode == "paginated" {
                result["nextCursor"] = json!("second page");
            }
        }
        let mut message =
            json!({"jsonrpc": "2.0", "id": request["id"], "result": result}).to_string();
        if matches!(mode, "unicode-value" | "unicode-key") {
            let encoded = format!(r"\u{:04x}{}", SPEC.as_bytes()[0], &SPEC[1..]);
            message = message.replace(SPEC, &encoded);
        }
        writeln!(out, "{message}").unwrap();
    }
    if mode == "hanging-mcp" {
        out.flush().unwrap();
        // Leave room for delayed polling after the two-second override.
        // The fixture still exits successfully within the default deadline.
        std::thread::sleep(Duration::from_secs(12));
    }
    ExitCode::SUCCESS
}

// ---- The world: a checkout E, synthetic rules and a fake candidate ----

static NEXT: AtomicUsize = AtomicUsize::new(0);
static FAKE_IMAGE: OnceLock<Vec<u8>> = OnceLock::new();

struct World {
    dir: PathBuf,
    tree: PathBuf,
    rules: PathBuf,
    fake: PathBuf,
    head: String,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl World {
    fn new(mode: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "release-gate-proof-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let tree = dir.join("e");
        std::fs::create_dir_all(&tree).unwrap();
        git(&tree, &["init", "-q", "-b", "main"]);
        put(
            &tree,
            "crates/mdkg-cli/Cargo.toml",
            b"[package]\nname = \"mdkg\"\nversion = \"9.9.9\"\n",
        );
        put(
            &tree,
            "README.md",
            b"Clean words: wave, sync-checkout, YYYY-MM-DD.\n",
        );
        put(&tree, "NOTICE", b"Copyright (c) 2026 Zorblax\n");
        put(&tree, "data/blob.bin", BLOB);
        let rules = dir.join("rules.toml");
        std::fs::write(&rules, RULES.replace("BLOB_SHA", &sha256(BLOB))).unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir(bin.join("empty-home")).unwrap();
        let fake = bin.join("mdkg");
        // Cargo can relink the harness while its tests are running. Keep the
        // copied debug binary outside `bin/mdkg` and launch it through a tiny
        // wrapper so `bin/mdkg` itself embeds no host `.cargo`/`.rustup` paths.
        let harness = dir.join("harness-bin");
        let image =
            FAKE_IMAGE.get_or_init(|| std::fs::read(std::env::current_exe().unwrap()).unwrap());
        std::fs::write(&harness, image).unwrap();
        std::fs::set_permissions(&harness, std::fs::Permissions::from_mode(0o755)).unwrap();
        let escaped = harness.to_str().unwrap().replace('\'', "'\\''");
        let wrapper = format!("#!/bin/sh\nMDKG_FAKE_SELF=\"$0\" exec '{escaped}' \"$@\"\n");
        std::fs::write(&fake, wrapper.as_bytes()).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(bin.join("fake.version"), "9.9.9").unwrap();
        std::fs::write(bin.join("fake.mode"), mode).unwrap();
        let mut world = World {
            dir,
            tree,
            rules,
            fake,
            head: String::new(),
        };
        world.commit("the clean control");
        // macOS can assess a fresh copy on its first exec. Do that before
        // timing any probe, including cases that explicitly use a short bound.
        passes(
            &Command::new(&world.fake)
                .arg("--version")
                .env_clear()
                .output()
                .unwrap(),
        );
        world
    }

    /// Commits the tree; the fake reports that commit.
    fn commit(&mut self, message: &str) {
        git(&self.tree, &["add", "-A"]);
        git(&self.tree, &["commit", "-q", "-m", message]);
        self.head = git(&self.tree, &["rev-parse", "HEAD"]);
        std::fs::write(self.dir.join("bin/fake.commit"), &self.head).unwrap();
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.dir.join("bin/fake.mode"), mode).unwrap();
    }

    fn receipt(&self) -> PathBuf {
        self.dir.join("receipt.json")
    }

    fn check(&self) -> Output {
        self.check_paths(&self.fake, &self.receipt())
    }

    fn check_paths(&self, candidate: &Path, out: &Path) -> Output {
        self.check_command(candidate, out).output().unwrap()
    }

    fn check_command(&self, candidate: &Path, out: &Path) -> Command {
        let mut command = Command::new(XTASK);
        command.args([
            "release-gate",
            "check",
            "--rules",
            &s(&self.rules),
            "--tree",
            &s(&self.tree),
            "--bin",
            &format!("candidate={}", s(candidate)),
            "--out",
            &s(out),
        ]);
        command
    }

    fn verify(&self, head: &str, required: &str) -> Output {
        xtask(&[
            "release-gate",
            "verify",
            "--receipt",
            &s(&self.receipt()),
            "--expected-head",
            head,
            "--required-cases",
            required,
        ])
    }

    /// A passing check's receipt, as JSON.
    fn passed(&self) -> Value {
        passes(&self.check());
        serde_json::from_slice(&std::fs::read(self.receipt()).unwrap()).unwrap()
    }

    fn rewrite(&self, receipt: &Value) {
        std::fs::write(self.receipt(), serde_json::to_vec_pretty(receipt).unwrap()).unwrap();
    }
}

fn s(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn xtask(args: &[&str]) -> Output {
    Command::new(XTASK).args(args).output().unwrap()
}

fn passes(out: &Output) {
    assert!(
        out.status.success(),
        "expected a pass: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Fails with exit 1 and `code` (and `detail`) in its message.
fn refused(out: &Output, code: &str, detail: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(code) && stderr.contains(detail),
        "want {code} {detail:?}: {stderr}"
    );
}
