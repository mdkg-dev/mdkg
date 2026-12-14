//! The setup commands: `init`, `doctor` and `skills`, each in a temporary
//! repository.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mdkg_api::init::SHIPPED_SKILLS;
use serde_json::Value;

mod common;
use common::test_git;

const BIN: &str = env!("CARGO_BIN_EXE_mdkg");

/// A fresh folder, optionally a git repository.
fn temp(name: &str, git: bool) -> PathBuf {
    let dir = common::temp::dir(&format!("mdkg-setup-{name}"));
    let dir = std::fs::canonicalize(&dir).expect("canonical");
    if git {
        test_git::init(&dir, "main");
    }
    dir
}

fn run(dir: &Path, args: &[&str]) -> Output {
    common::without_launcher_env(&mut Command::new(BIN))
        .args(args)
        .current_dir(dir)
        .env("MDKG_ACTOR", "tester")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("run the binary")
}

fn json(dir: &Path, args: &[&str]) -> (i32, Value) {
    let out = run(dir, args);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "no JSON from {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code().unwrap_or(-1), v)
}

fn codes(v: &Value) -> Vec<String> {
    v["diagnostics"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d["code"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn config(dir: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(".mdkg/config.json")).expect("config"))
        .expect("config is JSON")
}

fn is_uuid_v7(s: &str) -> bool {
    s.len() == 36
        && s.as_bytes()[14] == b'7'
        && s.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
}

/// Every file under a folder, relative to it, sorted, leaving out `.git`.
fn tree(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = walk(dir)
        .into_iter()
        .filter_map(|p| {
            p.strip_prefix(dir)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
        })
        .filter(|r| !r.starts_with(".git/"))
        .collect();
    out.sort();
    out
}

/// Every file's bytes, to show a command left them all alone.
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    tree(dir)
        .into_iter()
        .map(|r| {
            let bytes = std::fs::read(dir.join(&r)).unwrap_or_default();
            (r, bytes)
        })
        .collect()
}

const AGENT_READY: &[&str] = &[
    ".agents/skills/.mdkg-managed.json",
    ".agents/skills/mdkg-capability-advisor/SKILL.md",
    ".agents/skills/mdkg-workflow/SKILL.md",
    ".claude/skills/.mdkg-managed.json",
    ".claude/skills/mdkg-capability-advisor/SKILL.md",
    ".claude/skills/mdkg-workflow/SKILL.md",
    ".codex/config.toml",
    ".mcp.json",
    ".mdkg/.gitattributes",
    ".mdkg/README.md",
    ".mdkg/config.json",
    ".mdkg/skills/mdkg-capability-advisor/SKILL.md",
    ".mdkg/skills/mdkg-workflow/SKILL.md",
    "AGENTS.md",
    "opencode.json",
];

/// Every projection there was before they were opt-in.
const ALL_PROJECTIONS: &[&str] = &[
    "agents-md",
    "mcp:claude",
    "mcp:codex",
    "mcp:opencode",
    "skills:.agents/skills",
    "skills:.claude/skills",
];

/// Lists `names` as the config's projections, without syncing them.
fn declare(dir: &Path, names: &[&str]) {
    let mut cfg = config(dir);
    cfg["projections"] = serde_json::json!(names);
    let text = serde_json::to_string_pretty(&cfg).expect("json") + "\n";
    std::fs::write(dir.join(".mdkg/config.json"), text).expect("write");
}

/// Enables `names` with install, which lists them in the config and
/// syncs them.
fn enable(dir: &Path, names: &[&str]) {
    let (code, v) = json(dir, &["install", "--enable", &names.join(","), "--json"]);
    assert_eq!(code, 0, "{v}");
}

/// The skill mirrors alone.
const MIRRORS: &[&str] = &["skills:.agents/skills", "skills:.claude/skills"];

#[test]
fn init_writes_only_mdkg_until_projections_are_enabled() {
    let dir = temp("init-b", true);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    common::conforms("init", &v);
    // Init writes only its README, config, shipped skills and the node
    // merge driver's attributes inside .mdkg.
    // No nodes, templates or harness integrations are created.
    assert_eq!(
        tree(&dir),
        [
            ".mdkg/.gitattributes",
            ".mdkg/README.md",
            ".mdkg/config.json",
            ".mdkg/skills/mdkg-capability-advisor/SKILL.md",
            ".mdkg/skills/mdkg-workflow/SKILL.md"
        ],
        "{v}"
    );
    assert!(
        v["data"]["notes"].to_string().contains("install --enable"),
        "{v}"
    );
    // The config is the consult's, key for key, opting into nothing.
    let cfg = config(&dir);
    let keys: Vec<&String> = cfg.as_object().expect("object").keys().collect();
    assert_eq!(
        keys,
        [
            "schema_version",
            "format_version",
            "graph_id",
            "work",
            "orchestration",
            "projections"
        ]
    );
    assert_eq!(cfg["projections"], serde_json::json!([]));
    let (code, sv) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{sv}");
    assert_eq!(codes(&sv), Vec::<String>::new(), "{sv}");
    // Enabling every projection gives what init wrote before opt-in.
    enable(&dir, ALL_PROJECTIONS);
    assert_eq!(tree(&dir), AGENT_READY);
    assert_eq!(cfg["schema_version"], 3);
    assert_eq!(cfg["format_version"], "0.7");
    let id = cfg["graph_id"].as_str().expect("graph_id");
    assert!(is_uuid_v7(id), "{id}");
    assert_eq!(v["data"]["graph_id"], id);
    assert_eq!(cfg["work"]["location"], "local");
    assert_eq!(cfg["orchestration"]["branch"], "agent/{agent}");
    assert_eq!(cfg["orchestration"]["worktree"], ".worktrees/{agent}");
    assert!(!dir.join(".gitignore").exists(), "no worktree exists yet");
    // The agents' configs start this binary: the path it was run by, since
    // the test binary isn't `mdkg` on PATH.
    let mcp: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join(".mcp.json")).expect("mcp"))
            .expect("json");
    assert_eq!(mcp["mcpServers"]["mdkg"]["command"], BIN, "{mcp}");
    assert!(
        std::fs::read_to_string(dir.join("AGENTS.md"))
            .expect("agents")
            .contains("mdkg")
    );
    // The seeded skill is the shipped one, mirrored.
    let skill = std::fs::read(dir.join(".mdkg/skills/mdkg-workflow/SKILL.md")).expect("skill");
    assert_eq!(
        std::fs::read(dir.join(".claude/skills/mdkg-workflow/SKILL.md")).expect("mirror"),
        skill
    );
    let (code, sv) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{sv}");
    assert_eq!(codes(&sv), Vec::<String>::new(), "{sv}");
    // Two graphs never share an id.
    let other = temp("init-b2", true);
    json(&other, &["init", "--json"]);
    assert_ne!(config(&other)["graph_id"], cfg["graph_id"]);
}

#[test]
fn init_graph_only_writes_the_config_and_readme() {
    let dir = temp("init-graph-only", true);
    let (code, v) = json(&dir, &["init", "--graph-only", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        tree(&dir),
        [
            ".mdkg/.gitattributes",
            ".mdkg/README.md",
            ".mdkg/config.json"
        ],
        "{v}"
    );
    assert_eq!(v["data"]["agents"], false);
    // Its guide names both shipped skills it left out, with both adds.
    let guide = std::fs::read_to_string(dir.join(".mdkg/README.md")).expect("guide");
    assert!(
        guide.contains("mdkg skills add mdkg-workflow\nmdkg skills add mdkg-capability-advisor\n"),
        "{guide}"
    );
    // `skills add` brings the shipped skill in later; it's mirrored once a
    // mirror is enabled.
    let (code, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_eq!(code, 0, "{v}");
    common::conforms("skills.add", &v);
    assert_eq!(v["data"]["action"], "created");
    assert!(
        !dir.join(".agents").exists(),
        "no mirror until one is enabled"
    );
    enable(&dir, &["skills:.agents/skills"]);
    assert!(dir.join(".agents/skills/mdkg-workflow/SKILL.md").is_file());
    assert!(!dir.join(".claude").exists());
    let (_, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_eq!(v["data"]["action"], "kept", "{v}");
    // The project's own edit is never replaced.
    std::fs::write(
        dir.join(".mdkg/skills/mdkg-workflow/SKILL.md"),
        "---\nname: mdkg-workflow\ndescription: ours\n---\n",
    )
    .expect("write");
    let (code, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["skill.exists"]);
    // Unless --replace asks for the shipped copy: replaced and mirrored.
    let (code, v) = json(
        &dir,
        &["skills", "add", "mdkg-workflow", "--replace", "--json"],
    );
    assert_eq!(code, 0, "{v}");
    common::conforms("skills.add", &v);
    assert_eq!(v["data"]["action"], "replaced", "{v}");
    let shipped = std::fs::read(dir.join(".mdkg/skills/mdkg-workflow/SKILL.md")).expect("skill");
    assert!(!String::from_utf8_lossy(&shipped).contains("description: ours"));
    assert_eq!(
        std::fs::read(dir.join(".agents/skills/mdkg-workflow/SKILL.md")).expect("mirror"),
        shipped
    );
    let (code, v) = json(&dir, &["skills", "add", "something-else", "--json"]);
    assert_eq!(code, 3, "{v}");
    assert_eq!(codes(&v), ["skill.not_found"]);
    let hint = v["diagnostics"][0]["hint"].as_str().unwrap_or_default();
    for shipped in &SHIPPED_SKILLS {
        assert!(hint.contains(shipped.slug), "{v}");
    }
}

/// Every skill the binary ships (the production table) is seeded by init
/// and passes `skills validate` with no errors and no warnings (strict
/// YAML: quoted flow-list tags); after `--graph-only`, `skills add` brings
/// each in, its mirror appears once a mirror is enabled, and validate
/// (which checks the mirrors too) stays clean.
#[test]
fn init_and_skills_add_ship_every_skill_and_each_validates_clean() {
    let clean = |dir: &Path, args: &[&str]| {
        let (code, sv) = json(dir, args);
        assert_eq!(code, 0, "{sv}");
        assert_eq!(sv["data"]["errors"], 0, "{sv}");
        assert_eq!(sv["data"]["warnings"], 0, "{sv}");
        assert_eq!(codes(&sv), Vec::<String>::new(), "{sv}");
        sv
    };
    let dir = temp("shipped-skills", true);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    for shipped in &SHIPPED_SKILLS {
        assert_eq!(
            std::fs::read_to_string(dir.join(shipped.path)).expect("seeded"),
            shipped.text,
            "{}",
            shipped.path
        );
        assert!(
            v["data"]["changes"]
                .as_array()
                .expect("changes")
                .iter()
                .any(|c| c["path"] == shipped.path && c["action"] == "created"),
            "{v}"
        );
        clean(&dir, &["skills", "validate", shipped.slug, "--json"]);
    }
    let sv = clean(&dir, &["skills", "validate", "--json"]);
    assert_eq!(sv["data"]["checked"], SHIPPED_SKILLS.len(), "{sv}");

    let dir = temp("shipped-skills-add", true);
    let (code, v) = json(&dir, &["init", "--graph-only", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!dir.join(".mdkg/skills").exists());
    for shipped in &SHIPPED_SKILLS {
        let (code, v) = json(&dir, &["skills", "add", shipped.slug, "--json"]);
        assert_eq!(code, 0, "{v}");
        common::conforms("skills.add", &v);
        assert_eq!(v["data"]["action"], "created", "{v}");
        assert_eq!(v["data"]["path"], shipped.path, "{v}");
    }
    enable(&dir, &["skills:.agents/skills"]);
    for shipped in &SHIPPED_SKILLS {
        let mirror = format!(".agents/skills/{}/SKILL.md", shipped.slug);
        assert!(dir.join(&mirror).is_file(), "{mirror}");
    }
    let sv = clean(&dir, &["skills", "validate", "--json"]);
    assert_eq!(sv["data"]["checked"], SHIPPED_SKILLS.len(), "{sv}");
}

#[test]
fn init_again_on_its_graph_changes_no_byte() {
    let dir = temp("init-again", true);
    json(&dir, &["init", "--json"]);
    let before = snapshot(&dir);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    common::conforms("init", &v);
    assert_eq!(v["data"]["already"], true);
    assert_eq!(v["data"]["graph_id"], config(&dir)["graph_id"]);
    // The same choices, given explicitly, are no conflict.
    let (code, v) = json(
        &dir,
        &[
            "init",
            "--work",
            "local",
            "--branch-pattern",
            "agent/{agent}",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn init_refuses_a_conflicting_choice_and_changes_no_byte() {
    let dir = temp("init-conflict", true);
    json(&dir, &["init", "--json"]);
    let before = snapshot(&dir);
    for args in [
        &["init", "--work", "shared", "--json"][..],
        &["init", "--branch-pattern", "lanes/{agent}", "--json"],
        &["init", "--worktree-pattern", "../wt-{agent}", "--json"],
    ] {
        let (code, v) = json(&dir, args);
        assert_eq!(code, 1, "{args:?}: {v}");
        assert_eq!(codes(&v), ["init.conflict"], "{args:?}");
    }
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn init_refuses_a_0_6_graph_and_points_to_migrate() {
    let dir = temp("init-legacy", true);
    std::fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
    std::fs::write(
        dir.join(".mdkg/config.json"),
        r#"{"schema_version": 1, "tool": "mdkg", "workspaces": {"root": {"path": ".", "enabled": true, "mdkg_dir": ".mdkg"}}}"#,
    )
    .expect("write");
    std::fs::write(
        dir.join(".mdkg/work/task-1-a.md"),
        "---\nid: task-1\ntype: task\ntitle: a\nstatus: todo\n---\n",
    )
    .expect("write");
    let before = snapshot(&dir);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["init.needs_migrate"]);
    assert!(
        v["diagnostics"][0]["hint"]
            .as_str()
            .unwrap_or("")
            .contains("migrate"),
        "{v}"
    );
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn init_leaves_a_malformed_config_or_an_unexplained_mdkg_alone() {
    // A config that isn't JSON: diagnosed, kept.
    let dir = temp("init-malformed", true);
    std::fs::create_dir_all(dir.join(".mdkg")).expect("mkdir");
    std::fs::write(dir.join(".mdkg/config.json"), "{ not json").expect("write");
    let before = snapshot(&dir);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_ne!(code, 0, "{v}");
    assert_eq!(codes(&v), ["config.unreadable"]);
    assert_eq!(snapshot(&dir), before);
    // Files init didn't write, and no config: kept, and refused.
    let dir = temp("init-unexplained", true);
    std::fs::create_dir_all(dir.join(".mdkg/work")).expect("mkdir");
    std::fs::write(dir.join(".mdkg/work/notes.md"), "mine").expect("write");
    let before = snapshot(&dir);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["init.unexplained"]);
    assert_eq!(snapshot(&dir), before);
    // A seeded skill someone edited isn't init's own output either.
    let dir = temp("init-edited-skill", true);
    std::fs::create_dir_all(dir.join(".mdkg/skills/mdkg-workflow")).expect("mkdir");
    std::fs::write(dir.join(".mdkg/skills/mdkg-workflow/SKILL.md"), "edited").expect("write");
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["init.unexplained"]);
}

#[test]
fn init_local_work_and_its_patterns() {
    let dir = temp("init-c", true);
    let (code, v) = json(
        &dir,
        &[
            "init",
            "--work",
            "local",
            "--branch-pattern",
            "lanes/{agent}",
            "--worktree-pattern",
            "../wt-{agent}",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{v}");
    let cfg = config(&dir);
    assert_eq!(cfg["work"]["location"], "local");
    assert_eq!(cfg["orchestration"]["branch"], "lanes/{agent}");
    // A worktree folder outside the checkout needs no ignore line.
    assert!(!dir.join(".gitignore").exists());
    // Shared work uses the canonical git location in config.
    let other = temp("init-none", true);
    json(
        &other,
        &["init", "--work", "shared", "--graph-only", "--json"],
    );
    assert_eq!(config(&other)["work"]["location"], "git");
}

#[test]
fn init_dry_run_writes_nothing() {
    let dir = temp("init-dry", true);
    let (code, v) = json(&dir, &["init", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["dry_run"], true);
    assert!(!v["data"]["changes"].as_array().expect("files").is_empty());
    assert_eq!(tree(&dir), Vec::<String>::new());
}

#[test]
fn init_refuses_bad_patterns_without_writing() {
    let dir = temp("init-bad", true);
    for args in [
        ["--branch-pattern", "agent"],
        ["--branch-pattern", "a b/{agent}"],
        ["--worktree-pattern", "/abs/{agent}"],
        ["--worktree-pattern", "x/../{agent}"],
        ["--worktree-pattern", "{agent}/{agent}"],
        ["--worktree-pattern", "wt/\"{agent}\""],
        ["--branch-pattern", "agent/\"{agent}\""],
        // What the launcher refuses, init refuses too.
        ["--worktree-pattern", "{agent}/wt"],
        // A `.` part, which an ignore line would keep but git wouldn't match.
        ["--worktree-pattern", "tools/./wt-{agent}"],
        ["--worktree-pattern", "./wt-{agent}"],
        // Further than beside the main checkout.
        ["--worktree-pattern", "../../tmp-escape/{agent}"],
        ["--branch-pattern", "refs/{agent}"],
    ] {
        let mut all = vec!["init"];
        all.extend(args);
        all.push("--json");
        let (code, v) = json(&dir, &all);
        assert_eq!(code, 1, "{args:?}: {v}");
        assert_eq!(codes(&v), ["usage.invalid_arguments"], "{args:?}");
        // Typed text isn't echoed.
        let message = v["diagnostics"][0]["message"].as_str().unwrap_or("");
        assert!(
            !message.contains("abs") && !message.contains("a b"),
            "{message}"
        );
    }
    assert_eq!(tree(&dir), Vec::<String>::new());
}

#[test]
fn init_leaves_gitignore_bytes_unchanged_in_both_work_modes() {
    for work in ["local", "shared"] {
        for original in [
            None,
            Some("target\n.worktrees\n"),
            Some("target"),
            Some("/.worktrees/\n!/.worktrees/\n"),
        ] {
            let dir = temp(
                &format!("init-ignore-{work}-{}", uuid::Uuid::now_v7()),
                false,
            );
            if let Some(bytes) = original {
                std::fs::write(dir.join(".gitignore"), bytes).expect("existing ignore");
            }
            let (code, v) = json(&dir, &["init", "--work", work, "--json"]);
            assert_eq!(code, 0, "{v}");
            assert_eq!(
                std::fs::read_to_string(dir.join(".gitignore"))
                    .ok()
                    .as_deref(),
                original
            );
            assert!(
                v["data"]["changes"]
                    .as_array()
                    .expect("changes")
                    .iter()
                    .all(|c| c["path"].as_str().is_some_and(|p| p.starts_with(".mdkg/")))
            );
            assert!(dir.join(".mdkg/README.md").is_file());
            std::fs::remove_dir_all(dir).expect("clean fixture");
        }
    }
}

#[test]
fn init_cli_readme_guides_opt_in_without_touching_user_files() {
    let dir = temp("init-guide-cli", false);
    std::fs::write(dir.join(".gitignore"), "target\r\n!keep\r\n").expect("ignore");
    std::fs::write(dir.join("AGENTS.md"), "project instructions\n").expect("instructions");
    let before = snapshot(&dir);
    let (code, preview) = json(&dir, &["init", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{preview}");
    assert_eq!(snapshot(&dir), before);
    assert!(
        preview["data"]["changes"]
            .as_array()
            .expect("changes")
            .iter()
            .any(|c| c["path"] == ".mdkg/README.md")
    );
    let out = run(&dir, &["init"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).expect("init output");
    assert!(text.contains(".mdkg/README.md") && text.contains("install --enable"));
    assert_eq!(
        std::fs::read_to_string(dir.join(".gitignore")).expect("ignore"),
        "target\r\n!keep\r\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("AGENTS.md")).expect("instructions"),
        "project instructions\n"
    );
    let guide = std::fs::read_to_string(dir.join(".mdkg/README.md")).expect("guide");
    assert!(guide.contains("mdkg skills sync"));
    assert!(guide.lines().any(|line| {
        line == "mdkg --root .worktrees/graph agents add worker --harness claude --role worker"
    }));
    assert!(
        guide
            .lines()
            .any(|line| line == "mdkg --root .worktrees/graph agents up worker")
    );
    assert!(
        !dir.join(".claude").exists()
            && !dir.join(".codex").exists()
            && !dir.join(".agents").exists()
    );
    std::fs::write(dir.join(".mdkg/README.md"), "edited guide\n").expect("edit guide");
    let before = snapshot(&dir);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["already"], true);
    assert_eq!(snapshot(&dir), before);
    std::fs::remove_dir_all(dir).expect("clean fixture");
}

#[test]
fn init_outside_git_warns_that_coordination_needs_it() {
    let dir = temp("init-nogit", false);
    let (code, v) = json(&dir, &["init", "--graph-only", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["git"], false);
    assert_eq!(codes(&v), ["io.git_failed"]);
}

/// A graph outside git answers its reads, and refuses coordination with
/// `io.git_failed`: the contract an operation keeps when it moves into the
/// kernel's library.
#[test]
fn graph_reads_answer_outside_git_and_coordination_refuses() {
    let dir = temp("reads-nogit", false);
    json(&dir, &["init", "--graph-only", "--json"]);
    let id = "task-01900000-0000-7000-8000-000000000002";
    std::fs::create_dir_all(dir.join(".mdkg/work")).expect("work");
    std::fs::write(
        dir.join(".mdkg/work/fix-login.md"),
        format!(
            "---\nid: {id}\ntype: task\ntitle: Fix login\nstatus: todo\npriority: 2\n\
             created: 2024-06-09T00:00:00.000Z\nupdated: 2024-06-09T00:00:00.000Z\n---\n{}",
            common::ACTIVE_TASK_BODY
        ),
    )
    .expect("node");
    let (code, v) = json(&dir, &["list", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(v.to_string().contains(id), "{v}");
    let (code, v) = json(&dir, &["show", id, "--json"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = json(&dir, &["next", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(v.to_string().contains(id), "{v}");
    let (code, v) = json(&dir, &["validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    skill(
        &dir,
        "review-code",
        "name: review-code\ndescription: Review a commit\ntags: [stage:review]",
    );
    let (code, v) = json(&dir, &["skills", "list", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["skills"][0]["slug"], "review-code", "{v}");
    let (code, v) = json(&dir, &["msg", "inbox", "--json"]);
    assert_eq!(code, 4, "{v}");
    assert_eq!(codes(&v), ["io.git_failed"]);
    // The agents operations the kernel runs refuse the same way, as
    // `agents events --follow`, which the CLI still runs, does.
    for args in [
        &["agents", "status", "--json"][..],
        &["agents", "status", "--no-probe", "--json"],
        &["agents", "events", "--json"],
        &["agents", "events", "--follow", "--json"],
        &["agents", "stop", "w1", "--drain", "--json"],
    ] {
        let (code, v) = json(&dir, args);
        assert_eq!(code, 4, "{args:?}: {v}");
        assert_eq!(codes(&v), ["io.git_failed"], "{args:?}: {v}");
    }
    assert!(!dir.join(".git").exists());
}

/// Outside git with no actor named there's no default actor (the
/// worktree's folder name). A graph-files operation, which answers outside
/// git once an actor is named, keeps the call's refusal for a missing
/// actor, its hint saying why there's no default; a launcher operation
/// refuses with the repository's error, as its command did.
#[test]
fn outside_git_with_no_actor_graph_files_ops_ask_for_one_and_launcher_ops_name_git() {
    let dir = temp("no-actor-nogit", false);
    json(&dir, &["init", "--graph-only", "--json"]);
    let unnamed = |args: &[&str]| -> (i32, Value) {
        let out = common::without_launcher_env(&mut Command::new(BIN))
            .args(args)
            .current_dir(&dir)
            .env_remove("MDKG_ACTOR")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("run the binary");
        let v = serde_json::from_slice(&out.stdout).expect("an envelope");
        (out.status.code().unwrap_or(-1), v)
    };
    for args in [
        &["format", "--json"][..],
        &["next", "--json"],
        &[
            "claim",
            "task-01900000-0000-7000-8000-000000000002",
            "--json",
        ],
    ] {
        let (code, v) = unnamed(args);
        assert_ne!(code, 0, "{args:?}: {v}");
        let d = &v["diagnostics"][0];
        assert_eq!(d["code"], "usage.invalid_arguments", "{args:?}: {v}");
        assert!(
            d["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("a call names no actor")),
            "{args:?}: {v}"
        );
        let hint = d["hint"].as_str().unwrap_or("");
        assert!(
            hint.starts_with("name the actor the call acts as")
                && hint.contains("there's no default actor")
                && hint.contains("not a git repository"),
            "{args:?}: {v}"
        );
    }
    // Named, the graph-files operations answer outside git.
    for args in [&["format", "--json"][..], &["next", "--json"]] {
        let (code, v) = json(&dir, args);
        assert_eq!(code, 0, "{args:?}: {v}");
    }
    for args in [
        &["agents", "stop", "w1", "--drain", "--json"][..],
        &["agents", "resume", "w1", "--json"],
    ] {
        let (code, v) = unnamed(args);
        assert_eq!(code, 4, "{args:?}: {v}");
        assert_eq!(codes(&v), ["io.git_failed"], "{args:?}: {v}");
        assert_eq!(
            v["diagnostics"][0]["hint"],
            "coordination needs the graph to be inside a git repository",
            "{args:?}: {v}"
        );
    }
}

/// Commits everything on main, so `new` and `claim` have a main.
fn commit_all(dir: &Path) {
    for args in [
        &["checkout", "-q", "-B", "main"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    ] {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git")
            .success();
        assert!(ok, "git {args:?}");
    }
}

#[test]
fn init_new_validate_shared_work_commits_the_task_in_the_graph() {
    let dir = temp("e2e-b", true);
    json(&dir, &["init", "--work", "shared", "--json"]);
    commit_all(&dir);
    let (code, v) = json(&dir, &["new", "task", "Parse the CSV header", "--json"]);
    assert_eq!(code, 0, "{v}");
    let id = v["data"]["node"]["id"].as_str().expect("id");
    let uuid = id.strip_prefix("task-").expect("task- id");
    assert!(is_uuid_v7(uuid), "{id}");
    let path = v["data"]["node"]["path"].as_str().expect("path");
    assert_eq!(path, ".mdkg/work/task-parse-the-csv-header.md", "{v}");
    assert!(dir.join(path).is_file());
    let (code, v) = json(&dir, &["validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    // A new task's Requirements section holds only the template's fenced
    // example, so the one warning is the lint asking for items (A28).
    assert_eq!(
        codes(&v),
        ["req.missing"],
        "a fresh graph validates clean but for the empty requirements: {v}"
    );
}

#[test]
fn new_nodes_from_local_and_bundled_templates_have_no_live_requirements() {
    let kinds = ["task", "bug", "feat", "spike", "edd", "prd"];
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.mdkg/templates/default");
    for local in [false, true] {
        // The local case copies this repository's own templates; the
        // public export's graph is a fresh `mdkg init` without them.
        if local && !source.is_dir() {
            eprintln!(
                "skipped the local templates: this repository has no .mdkg/templates/default"
            );
            continue;
        }
        let dir = temp(if local { "req-local" } else { "req-bundled" }, true);
        assert_eq!(json(&dir, &["init", "--work", "shared", "--json"]).0, 0);
        if local {
            let templates = dir.join(".mdkg/templates/default");
            std::fs::create_dir_all(&templates).expect("template directory");
            for kind in kinds {
                std::fs::copy(
                    source.join(format!("{kind}.md")),
                    templates.join(format!("{kind}.md")),
                )
                .expect("local template");
            }
        }
        commit_all(&dir);
        for kind in kinds {
            let title = format!("Example {kind}");
            let (code, out) = json(&dir, &["new", kind, &title, "--json"]);
            assert_eq!(code, 0, "{kind}, local={local}: {out}");
            let path = out["data"]["node"]["path"].as_str().expect("node path");
            let body = std::fs::read_to_string(dir.join(path)).expect("created node");
            let parsed = mdkg_graph::requirements::parse(&body);
            assert!(parsed.section_found, "{kind}, local={local}");
            assert_eq!(parsed.items, 0, "{kind}, local={local}");
            assert!(parsed.requirements.is_empty(), "{kind}, local={local}");
        }
        std::fs::remove_dir_all(dir).expect("remove fixture");
    }
}

#[test]
fn local_work_survives_install_and_all_three_start_hook_adapters() {
    let dir = temp("local-hooks", true);
    assert_eq!(json(&dir, &["init", "--work", "local", "--json"]).0, 0);
    configure_codex_hook_actor(&dir);
    commit_all(&dir);
    enable(&dir, &["hooks:claude", "hooks:codex", "hooks:opencode"]);
    assert_eq!(config(&dir)["work"]["location"], "local");
    let (code, node) = json(&dir, &["new", "task", "Local hook work", "--json"]);
    assert_eq!(code, 0, "{node}");
    let id = node["data"]["node"]["id"].as_str().unwrap();
    let private = c_node_file(&dir, id);
    assert!(private.is_file());
    assert!(!dir.join(".mdkg/work").exists());
    let (code, sent) = json(
        &dir,
        &[
            "--as",
            "sender",
            "msg",
            "send",
            "--to",
            "tester",
            "--kind",
            "note",
            "--text",
            "PRIVATE_LOCAL_BODY",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{sent}");
    let header = format!("#{} note from sender", sent["data"]["message"]["seq"]);
    for (i, harness) in ["claude", "codex", "opencode"].into_iter().enumerate() {
        let sid = format!("0192f3a0-0000-7000-8000-{i:012}");
        let input = serde_json::json!({"cwd":dir,"session_id":sid,"sessionID":sid,
                    "hook_event_name":if harness == "opencode" {"prompt"} else {"SessionStart"},"source":"startup"});
        let output = start_hook(&dir, harness, &input);
        assert!(
            output.status.success(),
            "{harness}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(&header), "{harness}: {text}");
        assert!(!text.contains("PRIVATE_LOCAL_BODY"), "{harness}: {text}");
    }
    assert!(private.is_file());
    assert!(!dir.join(".mdkg/work").exists());
}

/// An explicit actor flag does not establish a Codex receiver's worktree
/// identity. Configure the fixture location, as a real agent definition does.
fn configure_codex_hook_actor(dir: &Path) {
    let mut cfg = config(dir);
    cfg["agents"] = serde_json::json!({"tester":{"cwd":dir}});
    std::fs::write(
        dir.join(".mdkg/config.json"),
        serde_json::to_string_pretty(&cfg).expect("config JSON") + "\n",
    )
    .expect("fixture actor location");
}

fn start_hook(dir: &Path, harness: &str, input: &Value) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut command = Command::new(BIN);
    let mut child = common::without_launcher_env(&mut command)
        .current_dir(dir)
        .args(["--as", "tester", "hook", "start", "--harness", harness])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start hook");
    child
        .stdin
        .take()
        .expect("hook stdin")
        .write_all(input.to_string().as_bytes())
        .expect("hook input");
    child.wait_with_output().expect("hook output")
}

/// Mail hooks work without an agent mapping; only receiver registration
/// requires one. Identity reads only committed config, so the graph and its
/// mapped definition are committed.
#[test]
fn codex_hook_fixture_registers_only_with_actor_identity_in_local_and_shared_work() {
    for work in ["local", "shared"] {
        let dir = temp(&format!("hook-identity-{work}"), true);
        assert_eq!(
            json(&dir, &["init", "--work", work, "--no-gitignore", "--json"]).0,
            0
        );
        declare(&dir, &["hooks:codex"]);
        commit_all(&dir);
        let input = serde_json::json!({"cwd":dir,
            "session_id":"0192f3a0-0000-7000-8000-000000000001",
            "hook_event_name":"SessionStart","source":"startup"});
        let common = mdkg_coord_sqlite::git::common_dir(&dir).expect("common");
        let before = start_hook(&dir, "codex", &input);
        assert_eq!(before.status.code(), Some(0), "{work}: {before:?}");
        assert!(before.stdout.is_empty(), "{work}: {before:?}");
        assert!(before.stderr.is_empty(), "{work}: {before:?}");
        assert!(
            !mdkg_session::hooks::dir(&common).join("receiver").exists(),
            "a plain mail hook must not register a receiver"
        );

        let (code, sent) = json(
            &dir,
            &[
                "--as",
                "sender",
                "msg",
                "send",
                "--to",
                "tester",
                "--kind",
                "handoff",
                "--text",
                "PRIVATE_IDENTITY_FIXTURE_BODY",
                "--json",
            ],
        );
        assert_eq!(code, 0, "{work}: {sent}");
        let header = format!("#{} handoff from sender", sent["data"]["message"]["seq"]);
        let unmapped = start_hook(&dir, "codex", &input);
        assert_eq!(unmapped.status.code(), Some(0), "{work}: {unmapped:?}");
        assert!(unmapped.stderr.is_empty(), "{work}: {unmapped:?}");
        let context = String::from_utf8(unmapped.stdout).expect("hook context");
        assert!(context.contains(&header), "{work}: {context}");
        assert!(!context.contains("PRIVATE_IDENTITY_FIXTURE_BODY"));
        assert!(
            !mdkg_session::hooks::dir(&common).join("receiver").exists(),
            "mail and --as do not establish receiver identity"
        );

        configure_codex_hook_actor(&dir);
        commit_all(&dir);
        let after = start_hook(&dir, "codex", &input);
        assert_eq!(after.status.code(), Some(0), "{work}: {after:?}");
        assert!(after.stderr.is_empty(), "{work}: {after:?}");
        let context = String::from_utf8(after.stdout).expect("hook context");
        assert!(context.contains(&header), "{work}: {context}");
        assert!(!context.contains("PRIVATE_IDENTITY_FIXTURE_BODY"));
        let route = mdkg_run::receiver::route::read(&common, "tester")
            .expect("receiver route")
            .expect("configured actor registers its receiver");
        assert_eq!(route.session.as_deref(), input["session_id"].as_str());
        assert_eq!(route.cwd.as_deref(), Some(dir.as_path()));
        assert!(!route.suspended);
        std::fs::remove_dir_all(&dir).expect("remove fixture");
    }
}

#[test]
fn init_new_validate_local_work_keeps_the_task_out_of_the_checkout() {
    let dir = temp("e2e-c", true);
    json(&dir, &["init", "--work", "local", "--json"]);
    common::claimable_work_template(&dir, "task");
    commit_all(&dir);
    let (code, v) = json(&dir, &["new", "task", "Parse the CSV header", "--json"]);
    assert_eq!(code, 0, "{v}");
    let id = v["data"]["node"]["id"].as_str().expect("id");
    assert!(
        is_uuid_v7(id.strip_prefix("task-").expect("task- id")),
        "{id}"
    );
    // The task's file is beside the store in the git common dir, not in
    // the checkout, and git sees no change.
    let file = c_node_file(&dir, id);
    let common = std::fs::canonicalize(dir.join(".git")).expect("git dir");
    let real = std::fs::canonicalize(&file).expect("the task's file");
    assert!(real.starts_with(&common), "{}", real.display());
    assert!(!dir.join(".mdkg/work").exists(), "{v}");
    // As text, the path outside the checkout says it's local work.
    let out = run(&dir, &["new", "task", "Another one"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(" (local work at "), "{text}");
    assert_git_clean(&dir);
    let (code, v) = json(&dir, &["validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    // Claimed and closed in place: the file says done, and git still sees
    // nothing.
    let (code, v) = json(&dir, &["claim", id, "--json"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = json(&dir, &["done", id, "--json"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = json(&dir, &["show", id, "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["node"]["status"], "done", "{v}");
    let text = std::fs::read_to_string(&file).expect("the task's file");
    assert!(text.lines().any(|l| l == "status: done"), "{text}");
    assert_git_clean(&dir);
}

/// A git folder inside the checkout (`git init --separate-git-dir`) gives
/// local work a relative path; `new` still labels it.
#[test]
fn new_labels_local_work_under_a_separate_git_dir_in_the_checkout() {
    let dir = temp("separate-git-dir", false);
    test_git::init_with(&dir, "main", &["--separate-git-dir", "repository-data"]);
    json(&dir, &["init", "--work", "local", "--json"]);
    std::fs::write(dir.join(".gitignore"), "/repository-data\n").expect("ignore");
    commit_all(&dir);
    let (code, v) = json(&dir, &["new", "task", "Local here", "--json"]);
    assert_eq!(code, 0, "{v}");
    let path = v["data"]["node"]["path"].as_str().expect("path");
    assert!(path.starts_with("repository-data/"), "{v}");
    let out = run(&dir, &["new", "task", "Another one"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(" (local work at repository-data/"), "{text}");
}

/// Where a node's file is: `show` gives its path from the graph root
/// (`.git/mdkg/work/…` for a profile C node).
fn c_node_file(dir: &Path, id: &str) -> PathBuf {
    let (code, v) = json(dir, &["show", id, "--fields", "path", "--json"]);
    assert_eq!(code, 0, "{v}");
    let path = dir.join(v["data"]["node"]["path"].as_str().expect("path"));
    assert!(path.is_file(), "{}", path.display());
    path
}

fn assert_git_clean(dir: &Path) {
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "{out:?}");
    let changes = String::from_utf8_lossy(&out.stdout);
    assert!(changes.trim().is_empty(), "git sees changes:\n{changes}");
}

fn status_of<'a>(v: &'a Value, name: &str) -> &'a str {
    v["data"]["checks"]
        .as_array()
        .and_then(|a| a.iter().find(|c| c["name"] == name))
        .and_then(|c| c["status"].as_str())
        .unwrap_or("absent")
}

#[test]
fn install_enable_and_disable_change_the_list_and_only_their_files() {
    let dir = temp("install-enable", true);
    json(&dir, &["init", "--json"]);
    let before = snapshot(&dir);
    // A dry run writes nothing, the config included.
    let (code, v) = json(
        &dir,
        &["install", "--enable", "mcp:claude", "--dry-run", "--json"],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(snapshot(&dir), before);
    let (code, v) = json(&dir, &["install", "--enable", "mcp:claude", "--json"]);
    assert_eq!(code, 0, "{v}");
    common::conforms("install", &v);
    assert_eq!(
        config(&dir)["projections"],
        serde_json::json!(["mcp:claude"])
    );
    let added: Vec<String> = tree(&dir)
        .into_iter()
        .filter(|f| !before.iter().any(|(b, _)| b == f))
        .collect();
    assert_eq!(added, [".mcp.json"]);
    // A plain sync keeps to the list.
    let (code, v) = json(&dir, &["install", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!dir.join("AGENTS.md").exists() && !dir.join(".claude").exists());
    // Disabled: off the list, and the file only mdkg wrote is gone.
    let (code, v) = json(&dir, &["install", "--disable", "mcp:claude", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(config(&dir)["projections"], serde_json::json!([]));
    assert!(!dir.join(".mcp.json").exists());
    // Names are checked before anything is read; undo takes no list.
    let (code, v) = json(&dir, &["install", "--enable", "mcp:emacs", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["usage.invalid_arguments"]);
    let out = run(&dir, &["install", "--undo", "--enable", "agents-md"]);
    assert!(!out.status.success());
}

#[test]
fn fresh_init_installs_all_three_hook_defaults_and_projections() {
    let dir = temp("install-all-hook-defaults", true);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(config(&dir)["projections"], serde_json::json!([]));
    assert!(!dir.join(".mdkg/hooks").exists());
    let hooks = ["hooks:claude", "hooks:codex", "hooks:opencode"];
    enable(&dir, &hooks);
    assert_eq!(config(&dir)["projections"], serde_json::json!(hooks));
    for (canonical, target, expected) in [
        (
            ".mdkg/hooks/claude/settings.json",
            ".claude/settings.local.json",
            mdkg_run::hooks::claude_canonical(BIN),
        ),
        (
            ".mdkg/hooks/codex/hooks.json",
            ".codex/hooks.json",
            mdkg_run::codex_hooks::codex_fragment(BIN),
        ),
        (
            ".mdkg/hooks/opencode/mdkg/server.ts",
            ".opencode/plugins/mdkg/server.ts",
            mdkg_run::hooks::opencode_plugin(BIN),
        ),
    ] {
        let definition = std::fs::read_to_string(dir.join(canonical)).expect("canonical");
        let projected = std::fs::read_to_string(dir.join(target)).expect("projection");
        assert!(!definition.is_empty(), "{canonical}");
        assert_eq!(definition, expected, "{canonical}");
        if canonical.ends_with(".json") {
            assert_eq!(
                serde_json::from_str::<Value>(&projected).expect("target JSON"),
                serde_json::from_str::<Value>(&definition).expect("canonical JSON"),
                "{target}"
            );
        } else {
            assert_eq!(projected, definition, "{target}");
        }
    }
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "hooks"), "ok", "{v}");
    // Opting into hooks neither enables other projections nor writes trust.
    for path in [
        "AGENTS.md",
        ".mcp.json",
        ".codex/config.toml",
        "opencode.json",
    ] {
        assert!(!dir.join(path).exists(), "unexpected projection: {path}");
    }
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn install_ships_hooks_and_preserves_the_users_files() {
    for undo in [false, true] {
        let dir = temp(&format!("install-shipped-hooks-{undo}"), true);
        let (code, v) = json(&dir, &["init", "--json"]);
        assert_eq!(code, 0, "{v}");
        let user = serde_json::json!({
            "model": "user-model",
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "./notify.sh"}]}],
                "Notification": [{"hooks": [{"type": "command", "command": "./alert.sh"}]}]
            }
        });
        let settings = dir.join(".claude/settings.local.json");
        std::fs::create_dir_all(settings.parent().expect("parent")).expect("mkdir");
        std::fs::write(&settings, serde_json::to_string(&user).expect("json")).expect("write");
        let before = snapshot(&dir);
        let (code, v) = json(
            &dir,
            &[
                "install",
                "--enable",
                "hooks:claude,hooks:opencode",
                "--dry-run",
                "--json",
            ],
        );
        assert_eq!(code, 0, "{v}");
        assert_eq!(snapshot(&dir), before, "dry run writes no canonical files");

        enable(&dir, &["hooks:claude"]);
        let canonical = dir.join(".mdkg/hooks/claude/settings.json");
        let shipped = mdkg_run::hooks::claude_canonical(BIN);
        assert_eq!(
            std::fs::read_to_string(&canonical).expect("canonical"),
            shipped
        );
        let merged: Value =
            serde_json::from_slice(&std::fs::read(&settings).expect("read")).expect("json");
        assert_eq!(merged["model"], user["model"]);
        assert_eq!(
            merged["hooks"]["Notification"],
            user["hooks"]["Notification"]
        );
        assert_eq!(merged["hooks"]["Stop"][0], user["hooks"]["Stop"][0]);
        let fragment: Value = serde_json::from_str(&shipped).expect("fragment");
        for (event, entries) in fragment["hooks"].as_object().expect("hooks") {
            let mut expected = user["hooks"][event].as_array().cloned().unwrap_or_default();
            expected.extend(entries.as_array().expect("entries").iter().cloned());
            assert_eq!(
                merged["hooks"][event],
                serde_json::json!(expected),
                "{event}"
            );
        }
        assert!(!dir.join(".opencode").exists());
        assert!(!dir.join(".codex").exists());
        assert!(!dir.join(".mcp.json").exists());

        enable(&dir, &["hooks:opencode"]);
        let plugin_canonical = dir.join(".mdkg/hooks/opencode/mdkg/server.ts");
        let plugin = dir.join(".opencode/plugins/mdkg/server.ts");
        let shipped_plugin = mdkg_run::hooks::opencode_plugin(BIN);
        assert_eq!(
            std::fs::read_to_string(&plugin_canonical).expect("canonical"),
            shipped_plugin
        );
        assert_eq!(
            std::fs::read_to_string(&plugin).expect("plugin"),
            shipped_plugin
        );
        assert!(!dir.join(".opencode/plugins/mdkg.ts").exists());
        let synced = snapshot(&dir);
        let (code, v) = json(&dir, &["install", "--json"]);
        assert_eq!(code, 0, "{v}");
        assert_eq!(
            snapshot(&dir),
            synced,
            "sync does not duplicate hook entries"
        );
        let (_, v) = json(&dir, &["doctor", "--json"]);
        assert_eq!(status_of(&v, "hooks"), "ok", "{v}");

        let args: &[&str] = if undo {
            &["install", "--undo", "--json"]
        } else {
            &[
                "install",
                "--disable",
                "hooks:claude,hooks:opencode",
                "--json",
            ]
        };
        let (code, v) = json(&dir, args);
        assert_eq!(code, 0, "{v}");
        let left: Value =
            serde_json::from_slice(&std::fs::read(&settings).expect("read")).expect("json");
        assert_eq!(left, user);
        assert_eq!(config(&dir)["projections"], serde_json::json!([]));
        assert!(!plugin.exists());
        if undo {
            assert_eq!(snapshot(&dir), before, "undo restores the original bytes");
        } else {
            assert_eq!(
                std::fs::read_to_string(&canonical).expect("canonical"),
                shipped
            );
            assert_eq!(
                std::fs::read_to_string(&plugin_canonical).expect("canonical"),
                shipped_plugin
            );
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}

#[test]
fn doctor_passes_a_fresh_graph() {
    let dir = temp("doctor-ok", true);
    json(&dir, &["init", "--json"]);
    let (code, v) = json(&dir, &["doctor", "--json"]);
    common::conforms("doctor", &v);
    assert_eq!(code, 0, "{v}");
    for name in ["binary", "git", "config", "graph", "mirrors", "store"] {
        assert_eq!(status_of(&v, name), "ok", "{name}: {v}");
    }
    // Nothing outside .mdkg is enabled yet: the skill alone is checked.
    assert_eq!(status_of(&v, "mcp"), "skip", "{v}");
    assert_eq!(status_of(&v, "agents"), "ok", "{v}");
    enable(&dir, ALL_PROJECTIONS);
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(code, 0, "{v}");
    for name in ["mirrors", "mcp", "agents"] {
        assert_eq!(status_of(&v, name), "ok", "{name}: {v}");
    }
    // Enabled but never synced is a warning, not a skip.
    std::fs::remove_file(dir.join(".mcp.json")).expect("rm");
    std::fs::remove_file(dir.join("AGENTS.md")).expect("rm");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "mcp"), "warning", "{v}");
    assert_eq!(status_of(&v, "agents"), "warning", "{v}");
    assert!(v.to_string().contains("mcp:claude is enabled"), "{v}");
    json(&dir, &["install", "--json"]);
    // From a subfolder too, as git finds its repository.
    std::fs::create_dir_all(dir.join("src/deep")).expect("mkdir");
    let (_, v) = json(&dir.join("src/deep"), &["doctor", "--json"]);
    assert_eq!(status_of(&v, "config"), "ok", "{v}");
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git")
        .success();
    assert!(ok, "git {args:?}");
}

fn check_of<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["data"]["checks"]
        .as_array()
        .and_then(|a| a.iter().find(|c| c["name"] == name))
        .unwrap_or(&Value::Null)
}

/// A graph with a nested workspace, optionally carrying private code
/// beside that workspace's dedicated graph folder.
fn nested_graph_shape(private_source: bool) -> PathBuf {
    let dir = temp("nested-graph-shape", false);
    test_git::init(&dir, "trunk");
    let (code, v) = json(&dir, &["init", "--graph-only", "--json"]);
    assert_eq!(code, 0, "{v}");
    let mut cfg = config(&dir);
    let mut nested = cfg.clone();
    nested["graph_id"] = serde_json::json!(uuid::Uuid::now_v7().to_string());
    std::fs::create_dir_all(dir.join("services/api/.mdkg")).expect("nested graph");
    std::fs::write(
        dir.join("services/api/.mdkg/config.json"),
        nested.to_string(),
    )
    .expect("nested config");
    cfg["workspaces"] = serde_json::json!({
        "root": {"path": ".", "enabled": true, "mdkg_dir": ".mdkg", "visibility": "private"},
        "api": {"path": "services/api", "enabled": true, "mdkg_dir": ".mdkg", "visibility": "private"}
    });
    std::fs::write(dir.join(".mdkg/config.json"), cfg.to_string()).expect("config");
    if private_source {
        std::fs::write(dir.join("services/api/private-source.rs"), "private code\n")
            .expect("source");
    }
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "nested graph"]);
    git(&dir, &["branch", "mdkg-graph"]);
    git(&dir, &["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
    let identity = format!(
        "mdkg.graph.{}.ref",
        cfg["graph_id"].as_str().expect("graph id")
    );
    git(&dir, &["config", &identity, "refs/heads/mdkg-graph"]);
    // A fixture-only remote: install neither fetches nor pushes.
    let remote = dir.join("private.git");
    git(
        &dir,
        &["remote", "add", "mine", remote.to_str().expect("path")],
    );
    let (code, v) = json(&dir, &["install", "--setup", "local", "--json"]);
    assert_eq!(code, 0, "{v}");
    dir
}

#[test]
fn professional_setup_refuses_source_beside_a_nested_graph() {
    let dir = nested_graph_shape(true);
    let config_before = std::fs::read(dir.join(".git/config")).expect("git config");
    let (code, v) = json(
        &dir,
        &[
            "install",
            "--setup",
            "professional",
            "--graph-remote",
            "mine",
            "--json",
        ],
    );
    assert_ne!(code, 0, "{v}");
    assert_eq!(codes(&v), ["graph.shape"], "{v}");
    assert_eq!(
        std::fs::read(dir.join(".git/config")).expect("git config"),
        config_before
    );
    // Doctor applies the same proof to an already-configured remote.
    git(&dir, &["config", "mdkg.graph.remote", "mine"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "graph.shape"), "error", "{v}");
}

#[test]
fn professional_setup_and_doctor_accept_a_pure_nested_graph() {
    let dir = nested_graph_shape(false);
    let (code, v) = json(
        &dir,
        &[
            "install",
            "--setup",
            "professional",
            "--graph-remote",
            "mine",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{v}");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "graph.shape"), "ok", "{v}");
    assert_eq!(check_of(&v, "graph.shape")["summary"], "graph-only", "{v}");
}

fn shape_git_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let out = mdkg_git::command(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .run(Some(input))
        .expect("git");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .expect("git output")
        .trim()
        .to_owned()
}

#[test]
fn personal_doctor_checks_invalid_paths_after_an_outside_entry() {
    for nested in [false, true] {
        let dir = nested_graph_shape(false);
        let graph = "refs/heads/mdkg-graph";
        let blob = shape_git_input(&dir, &["rev-parse", "HEAD:.mdkg/README.md"], b"");
        let mut entries = shape_git_input(&dir, &["ls-tree", "-z", graph], b"").into_bytes();
        if nested {
            let mut children = format!("100644 blob {blob}\tz").into_bytes();
            children.extend_from_slice(b"\xff\0");
            let tree = shape_git_input(&dir, &["mktree", "-z"], &children);
            entries.extend_from_slice(format!("040000 tree {tree}\ta\0").as_bytes());
        } else {
            entries.extend_from_slice(format!("100644 blob {blob}\ta\0").as_bytes());
            entries.extend_from_slice(format!("100644 blob {blob}\tz").as_bytes());
            entries.extend_from_slice(b"\xff\0");
        }
        let tree = shape_git_input(&dir, &["mktree", "-z"], &entries);
        let commit = shape_git_input(
            &dir,
            &["commit-tree", &tree, "-p", graph, "-m", "mixed full shape"],
            b"",
        );
        git(&dir, &["update-ref", graph, &commit]);
        let remote = dir.join("origin.git");
        git(
            &dir,
            &["remote", "add", "origin", remote.to_str().expect("path")],
        );
        git(&dir, &["config", "mdkg.graph.remote", "origin"]);
        let (_, v) = json(&dir, &["doctor", "--json"]);
        assert_eq!(status_of(&v, "graph.shape"), "error", "{v}");
    }
    // Readable full shapes are still kept for a personal graph.
    let dir = nested_graph_shape(true);
    let remote = dir.join("origin.git");
    git(
        &dir,
        &["remote", "add", "origin", remote.to_str().expect("path")],
    );
    git(&dir, &["config", "mdkg.graph.remote", "origin"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "graph.shape"), "ok", "{v}");
    assert_eq!(
        check_of(&v, "graph.shape")["summary"],
        "full shape (kept for a personal graph)",
        "{v}"
    );
}

/// A personal full shape whose remaining tree passes the walk's entry limit
/// warns (and fails `--strict`), with the code's remote; another remote is
/// still an error. It lowers the limit with MDKG_SHAPE_ENTRY_LIMIT, which
/// only a debug build reads, so a release-profile run skips it; the shipped
/// limit is pinned by the bin's the_shipped_shape_entry_limit_is_100_000.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs a debug build's MDKG_SHAPE_ENTRY_LIMIT"
)]
fn personal_doctor_warns_when_a_full_shape_passes_the_walk_budget() {
    let dir = nested_graph_shape(false);
    let graph = "refs/heads/mdkg-graph";
    let remote = dir.join("origin.git");
    git(
        &dir,
        &["remote", "add", "origin", remote.to_str().expect("path")],
    );
    git(&dir, &["config", "mdkg.graph.remote", "origin"]);
    // Doctor runs with this build first on PATH, so its `path` check is
    // ok, and with the remote approved and synced --strict passes before
    // the big tree. After it, the shape warns, and so does
    // graph.remote for the commit not pushed yet.
    let bin_dir = Path::new(BIN).parent().expect("the binary's folder");
    let path = std::env::join_paths(std::iter::once(bin_dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("PATH");
    let doctor = |args: &[&str]| {
        let out = common::without_launcher_env(&mut Command::new(BIN))
            .args(args)
            .current_dir(&dir)
            .env("MDKG_ACTOR", "tester")
            .env("PATH", &path)
            // A debug build's lowered walk limit, so the big tree trips it
            // in seconds; the shipped 100,000 is a unit test.
            .env("MDKG_SHAPE_ENTRY_LIMIT", "1000")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("run the binary");
        let v: Value = serde_json::from_slice(&out.stdout).expect("doctor's JSON");
        (out.status.code().unwrap_or(-1), v)
    };
    // A person approves the graph remote and syncs first (0.7.2 graph
    // sync), so its own row is no warning.
    test_git::init_with(&remote, "main", &["--bare"]);
    let (code, approved) = doctor(&["graph", "remote", "approve", "--json"]);
    assert_eq!(code, 0, "{approved}");
    let (code, synced) = doctor(&["graph", "sync", "--json"]);
    assert_eq!(code, 0, "{synced}");
    let (code, before) = doctor(&["doctor", "--strict", "--json"]);
    assert_eq!(status_of(&before, "graph.shape"), "ok", "{before}");
    assert_eq!(before["data"]["warnings"].as_u64(), Some(0), "{before}");
    assert_eq!(code, 0, "{before}");
    let blob = shape_git_input(&dir, &["rev-parse", "HEAD:.mdkg/README.md"], b"");
    // 12 small trees that a walk expands to 1,024 leaves and over 2,000
    // entries, past the lowered 1,000-entry limit.
    let mut big = shape_git_input(
        &dir,
        &["mktree", "-z"],
        format!("100644 blob {blob}\tleaf\0").as_bytes(),
    );
    for _ in 0..10 {
        big = shape_git_input(
            &dir,
            &["mktree", "-z"],
            format!("040000 tree {big}\ta\0040000 tree {big}\tb\0").as_bytes(),
        );
    }
    let mut entries = shape_git_input(&dir, &["ls-tree", "-z", graph], b"").into_bytes();
    // `README` (outside: the shape is full) sorts before `src`.
    entries.extend_from_slice(format!("100644 blob {blob}\tREADME\0").as_bytes());
    entries.extend_from_slice(format!("040000 tree {big}\tsrc\0").as_bytes());
    let tree = shape_git_input(&dir, &["mktree", "-z"], &entries);
    let commit = shape_git_input(
        &dir,
        &["commit-tree", &tree, "-p", graph, "-m", "a big full shape"],
        b"",
    );
    git(&dir, &["update-ref", graph, &commit]);
    // --strict fails on the shape's warning alone, with the personal remote
    // still configured: sync.json records the big commit as synced, so
    // graph.remote has nothing unpushed to warn about. One doctor run on the
    // big tree: each takes a minute.
    let state = dir.join(".git/mdkg/graph/sync.json");
    let mut synced: Value =
        serde_json::from_slice(&std::fs::read(&state).expect("sync.json")).expect("json");
    synced["accepted"] = commit.clone().into();
    std::fs::write(&state, synced.to_string()).expect("sync.json");
    let (code, v) = doctor(&["doctor", "--strict", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(status_of(&v, "graph.shape"), "warning", "{v}");
    assert_eq!(
        status_of(&v, "graph.remote"),
        "ok",
        "origin stays configured: {v}"
    );
    assert_eq!(v["data"]["warnings"].as_u64(), Some(1), "{v}");
    let summary = check_of(&v, "graph.shape")["summary"]
        .as_str()
        .expect("summary")
        .to_owned();
    assert!(summary.contains("wasn't checked"), "{v}");
    assert!(summary.contains("limit"), "{v}");
    let strict = v["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .find(|d| d["code"] == "doctor.check_failed")
        .expect("the strict failure");
    assert_eq!(strict["message"], "--strict: 1 check warned", "{v}");
    // Another remote than the code's is refused whatever the walk did.
    let other = dir.join("other.git");
    git(
        &dir,
        &["remote", "add", "other", other.to_str().expect("path")],
    );
    git(&dir, &["config", "mdkg.graph.remote", "other"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "graph.shape"), "error", "{v}");
}

#[test]
fn outside_empty_trees_refuse_setup_and_fail_doctor() {
    for name in [b"outside".as_slice(), b"outside-\xff".as_slice()] {
        let dir = nested_graph_shape(false);
        let graph = "refs/heads/mdkg-graph";
        let empty = shape_git_input(&dir, &["mktree", "-z"], b"");
        let mut entries = shape_git_input(&dir, &["ls-tree", "-z", graph], b"").into_bytes();
        entries.extend_from_slice(format!("040000 tree {empty}\t").as_bytes());
        entries.extend_from_slice(name);
        entries.push(0);
        let tree = shape_git_input(&dir, &["mktree", "-z"], &entries);
        let commit = shape_git_input(
            &dir,
            &[
                "commit-tree",
                &tree,
                "-p",
                graph,
                "-m",
                "outside empty tree",
            ],
            b"",
        );
        git(&dir, &["update-ref", graph, &commit]);
        let (code, v) = json(
            &dir,
            &[
                "install",
                "--setup",
                "professional",
                "--graph-remote",
                "mine",
                "--json",
            ],
        );
        assert_ne!(code, 0, "{v}");
        assert_eq!(codes(&v), ["graph.shape"], "{v}");
        git(&dir, &["config", "mdkg.graph.remote", "mine"]);
        let (_, v) = json(&dir, &["doctor", "--json"]);
        assert_eq!(status_of(&v, "graph.shape"), "error", "{v}");
    }
}

#[cfg(unix)]
#[test]
fn unclassifiable_nested_paths_refuse_setup_and_fail_doctor() {
    use std::os::unix::ffi::OsStringExt as _;

    let dir = nested_graph_shape(false);
    // macOS can't create this filename on disk. Put it straight into the
    // fixture index, reusing a blob, so the committed tree still tests it.
    let out = Command::new("git")
        .args(["rev-parse", "HEAD:.mdkg/README.md"])
        .current_dir(&dir)
        .output()
        .expect("blob");
    assert!(out.status.success(), "{out:?}");
    let blob = String::from_utf8(out.stdout).expect("object id");
    let name = std::ffi::OsString::from_vec(b"services/api/private-\xff.rs".to_vec());
    let status = Command::new("git")
        .args([
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            blob.trim(),
        ])
        .arg(name)
        .current_dir(&dir)
        .status()
        .expect("index");
    assert!(status.success());
    git(&dir, &["commit", "-q", "-m", "unclassifiable source path"]);
    git(&dir, &["update-ref", "refs/heads/mdkg-graph", "HEAD"]);
    let (code, v) = json(
        &dir,
        &[
            "install",
            "--setup",
            "professional",
            "--graph-remote",
            "mine",
            "--json",
        ],
    );
    assert_ne!(code, 0, "{v}");
    assert_eq!(codes(&v), ["graph.shape"], "{v}");
    git(&dir, &["config", "mdkg.graph.remote", "mine"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "graph.shape"), "error", "{v}");
}

#[test]
fn an_unborn_main_is_named_with_the_commit_that_makes_it() {
    let dir = temp("unborn", false);
    test_git::init(&dir, "main");
    let (code, v) = json(&dir, &["init", "--graph-only", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(codes(&v), ["io.git_failed"], "{v}");
    let first = v["data"]["next"][0].as_str().unwrap_or("");
    assert!(first.starts_with("git add -A && git commit"), "{v}");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "main"), "warning", "{v}");
    assert!(
        check_of(&v, "main")["hint"]
            .as_str()
            .unwrap_or("")
            .contains("git commit"),
        "{v}"
    );
    // The first commit makes it, and `new` works.
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "Start the graph"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "main"), "ok", "{v}");
    let (code, v) = json(&dir, &["new", "task", "First task", "--json"]);
    assert_eq!(code, 0, "{v}");
}

#[test]
fn a_repository_on_master_is_told_to_name_its_main_branch() {
    let dir = temp("on-master", false);
    test_git::init(&dir, "master");
    std::fs::write(dir.join("README.md"), "x\n").expect("write");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "first"]);
    let (_, v) = json(&dir, &["init", "--graph-only", "--json"]);
    assert_eq!(
        v["data"]["next"][0], "git config mdkg.mainRef master",
        "{v}"
    );
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "main"), "warning", "{v}");
    git(&dir, &["config", "mdkg.mainRef", "master"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "main"), "ok", "{v}");
}

/// `json`, with extra environment variables.
fn json_env(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> (i32, Value) {
    let mut cmd = Command::new(BIN);
    common::without_launcher_env(&mut cmd)
        .args(args)
        .current_dir(dir)
        .env("MDKG_ACTOR", "tester")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run the binary");
    let v: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    (out.status.code().unwrap_or(-1), v)
}

/// Runs init's suggested repair in a shell, with `env`, then `mdkg new`.
fn repair_then_new(dir: &Path, env: &[(&str, &str)]) {
    let (_, v) = json_env(dir, env, &["init", "--graph-only", "--json"]);
    let steps: Vec<String> = v["data"]["next"]
        .as_array()
        .expect("next")
        .iter()
        .filter_map(|s| s.as_str())
        .take_while(|s| !s.starts_with("mdkg "))
        .map(str::to_string)
        .collect();
    assert!(!steps.is_empty(), "{v}");
    let mut sh = Command::new("sh");
    sh.arg("-c")
        .arg(steps.join(" && "))
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com");
    for (k, val) in env {
        sh.env(k, val);
    }
    assert!(sh.status().expect("sh").success(), "{steps:?}");
    let (code, v) = json_env(dir, env, &["new", "task", "After the repair", "--json"]);
    assert_eq!(code, 0, "{steps:?}: {v}");
}

#[test]
fn the_suggested_repair_makes_new_work() {
    // An override naming the checked-out branch, which has no commit yet.
    let dir = temp("repair-override", false);
    test_git::init(&dir, "main");
    repair_then_new(&dir, &[("MDKG_MAIN_REF", "main")]);
    // An inherited GIT_DIR, which the user's own git would follow.
    let dir = temp("repair-gitdir", false);
    test_git::init(&dir, "main");
    repair_then_new(&dir, &[("GIT_DIR", "/nonexistent")]);
    // And an inherited object folder.
    let dir = temp("repair-objects", false);
    test_git::init(&dir, "main");
    repair_then_new(&dir, &[("GIT_OBJECT_DIRECTORY", "/nonexistent")]);
    // Unborn on master.
    let dir = temp("repair-master", false);
    test_git::init(&dir, "master");
    repair_then_new(&dir, &[]);
}

#[test]
fn the_main_branch_fix_covers_each_way_it_can_be_missing() {
    // Unborn on master: name it as main, then make the first commit.
    let dir = temp("unborn-master", false);
    test_git::init(&dir, "master");
    let (_, v) = json(&dir, &["init", "--graph-only", "--json"]);
    assert_eq!(
        v["data"]["next"][0], "git config mdkg.mainRef master",
        "{v}"
    );
    let second = v["data"]["next"][1].as_str().unwrap_or("");
    assert!(second.starts_with("git add -A && git commit"), "{v}");
    // An inherited GIT_DIR doesn't hide the repository from doctor.
    let (_, v) = json_env(&dir, &[("GIT_DIR", "/nonexistent")], &["doctor", "--json"]);
    assert_eq!(status_of(&v, "main"), "warning", "{v}");
    // The environment's override wins over the repository's config.
    git(&dir, &["config", "mdkg.mainRef", "master"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "first"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "main"), "ok", "{v}");
    let (_, v) = json_env(&dir, &[("MDKG_MAIN_REF", "missing")], &["doctor", "--json"]);
    assert_eq!(status_of(&v, "main"), "warning", "{v}");
    assert!(
        check_of(&v, "main")["hint"]
            .as_str()
            .unwrap_or("")
            .contains("MDKG_MAIN_REF"),
        "{v}"
    );
    // A branch name a shell would read is quoted in the command.
    let odd = temp("odd-branch", false);
    test_git::init(&odd, "rel$x`y`");
    std::fs::write(odd.join("README.md"), "x\n").expect("write");
    git(&odd, &["add", "-A"]);
    git(&odd, &["commit", "-q", "-m", "first"]);
    let (_, v) = json(&odd, &["init", "--graph-only", "--json"]);
    assert_eq!(
        v["data"]["next"][0], "git config mdkg.mainRef 'rel$x`y`'",
        "{v}"
    );
}

#[test]
fn doctor_checks_the_agents_instructions_are_this_builds() {
    // Handwritten unborn metadata keeps this regression runnable without
    // any Git-writing commands. All Git calls below are read-only.
    let dir = temp("doctor-agents", false);
    for path in [".git/objects", ".git/refs"] {
        std::fs::create_dir_all(dir.join(path)).expect("git metadata folder");
    }
    std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    std::fs::write(
        dir.join(".git/config"),
        "[core]\nrepositoryformatversion = 0\nbare = false\n",
    )
    .expect("git config");
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    enable(&dir, ALL_PROJECTIONS);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "agents"), "ok", "{v}");
    // An older block: install's fix.
    let agents = std::fs::read_to_string(dir.join("AGENTS.md")).expect("AGENTS.md");
    let marker = mdkg_session::projection::BLOCK_START;
    let old = agents.replacen(marker, &format!("{marker}\nOlder fixture instructions."), 1);
    assert_ne!(
        old, agents,
        "the old-block fixture must change the managed block"
    );
    std::fs::write(dir.join("AGENTS.md"), &old).expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "agents"), "warning", "{v}");
    assert!(
        check_of(&v, "agents")["hint"]
            .as_str()
            .unwrap_or("")
            .contains("install"),
        "{v}"
    );
    let (code, v) = json(&dir, &["install", "--json"]);
    assert_eq!(code, 0, "{v}");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "agents"), "ok", "{v}");
    // A CRLF AGENTS.md, as install keeps one, is still this build's block.
    let agents = std::fs::read_to_string(dir.join("AGENTS.md")).expect("AGENTS.md");
    let crlf = agents.replace('\n', "\r\n");
    assert_ne!(
        crlf, agents,
        "the line-ending fixture must change the generated text"
    );
    std::fs::write(dir.join("AGENTS.md"), crlf).expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "agents"), "ok", "{v}");
    std::fs::write(dir.join("AGENTS.md"), &agents).expect("write");
    // The project's own additions, at this build's version: fine, and said.
    let skill = dir.join(".mdkg/skills/mdkg-workflow/SKILL.md");
    let shipped = std::fs::read_to_string(&skill).expect("skill");
    std::fs::write(
        &skill,
        format!("{shipped}\n## This project\n\n- Run `make lint`.\n"),
    )
    .expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "agents"), "ok", "{v}");
    assert!(v.to_string().contains("own changes"), "{v}");
    // Whitespace the frontmatter parser takes is the same version.
    let spaced = shipped.replace("version: 0.7.10", "version :  0.7.10");
    assert_ne!(
        spaced, shipped,
        "the whitespace fixture must change the skill"
    );
    std::fs::write(&skill, spaced).expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "agents"), "ok", "{v}");
    // Another build's skill: bring in this build's.
    let older = shipped.replace("version: 0.7.10", "version: 0.6.9");
    assert_ne!(older, shipped, "the version fixture must change the skill");
    std::fs::write(&skill, older).expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "agents"), "warning", "{v}");
    assert!(
        check_of(&v, "agents")["hint"]
            .as_str()
            .unwrap_or("")
            .contains("skills add"),
        "{v}"
    );
}

#[test]
fn doctor_fails_without_a_config() {
    let dir = temp("doctor-none", true);
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(code, 2, "{v}");
    common::conforms("doctor", &v);
    assert_eq!(status_of(&v, "config"), "error");
    assert_eq!(status_of(&v, "graph"), "skip");
    assert!(codes(&v).contains(&"doctor.check_failed".to_string()));
}

#[test]
fn doctor_checks_the_0_7_config_keys() {
    let dir = temp("doctor-keys", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    let path = dir.join(".mdkg/config.json");
    // One that leads more than a folder up is valid, but doctor warns.
    let mut cfg = config(&dir);
    cfg["orchestration"] = serde_json::json!({"worktree": "../../agents/{agent}"});
    std::fs::write(&path, cfg.to_string()).expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "config"), "warning", "{v}");
    // A worktree pattern the launcher would refuse is an error here too.
    let mut cfg = config(&dir);
    cfg["orchestration"] = serde_json::json!({"worktree": "{agent}/wt"});
    std::fs::write(&path, cfg.to_string()).expect("write");
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(status_of(&v, "config"), "error", "{v}");
    let mut cfg = config(&dir);
    cfg["orchestration"] = serde_json::Value::Null;
    cfg["work"]["location"] = "everything".into();
    std::fs::write(&path, cfg.to_string()).expect("write");
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(status_of(&v, "config"), "error");
    // A migrated identity-v2 graph keeps its v4 graph_id.
    let mut cfg = config(&dir);
    cfg["work"]["location"] = "git".into();
    cfg["graph_id"] = "6f1c2b3a-4d5e-4f60-8a9b-9c0d1e2f3a4b".into();
    std::fs::write(&path, cfg.to_string()).expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "config"), "ok", "{v}");
    cfg["graph_id"] = "6F1C2B3A-4D5E-4F60-8A9B-9C0D1E2F3A4B".into();
    std::fs::write(&path, cfg.to_string()).expect("write");
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(status_of(&v, "config"), "error");
    // A 0.6-era config only warns (migrate moves it), unless --strict.
    std::fs::write(
        &path,
        r#"{"schema_version": 1, "tool": "mdkg", "workspaces": {"root": {"path": ".", "enabled": true, "mdkg_dir": ".mdkg"}}}"#,
    )
    .expect("write");
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "config"), "warning", "{v}");
    let warned_only = v["data"]["errors"] == 0;
    assert!(warned_only == (code == 0), "{v}");
    let (code, v) = json(&dir, &["doctor", "--strict", "--json"]);
    assert_eq!(code, 2);
    // ok is false exactly when an error diagnostic is there.
    assert_eq!(v["ok"], false);
    assert!(
        v["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .any(|d| d["severity"] == "error"),
        "{v}"
    );
}

/// Sets a store's `meta` schema, as an older or newer build would leave it.
fn set_schema(store: &Path, schema: &str) {
    let conn = rusqlite::Connection::open(store).expect("open store");
    conn.execute("UPDATE meta SET value = ?1 WHERE key = 'schema'", [schema])
        .expect("set schema");
}

#[test]
fn doctor_reads_the_store_without_upgrading_it() {
    let dir = temp("doctor-store", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    std::fs::write(dir.join("a.txt"), "a").expect("write");
    // Claims settle on main, which needs a commit.
    for args in [
        &["checkout", "-q", "-b", "main"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    ] {
        let ok = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .status()
            .expect("git")
            .success();
        assert!(ok, "git {args:?}");
    }
    // A claim creates the store.
    let out = run(&dir, &["claim", "a.txt"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let store = dir.join(".git/mdkg/coord.sqlite");
    assert!(store.is_file());
    let current: String = rusqlite::Connection::open(&store)
        .expect("open store")
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })
        .expect("schema");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "store"), "ok", "{v}");

    // An older store is reported, and left exactly as it was.
    set_schema(&store, "1");
    let before = std::fs::read(&store).expect("store");
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "store"), "warning", "{v}");
    assert_eq!(code, 0, "{v}");
    assert_eq!(std::fs::read(&store).expect("store"), before);
    let copies = std::fs::read_dir(store.parent().expect("dir"))
        .expect("list")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".pre-"))
        .count();
    assert_eq!(copies, 0, "doctor took no upgrade copy");

    // A newer one is a warning with its version: this build's other commands
    // refuse it, and --strict fails on it.
    set_schema(&store, "99");
    let (code, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "store"), "warning", "{v}");
    assert_eq!(code, 0, "{v}");
    let check = v["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|c| c["name"] == "store")
        .expect("store check");
    assert_eq!(check["store_schema"], 99, "{v}");
    assert_eq!(check["upgrade_needed"], false, "{v}");
    // --strict fails on exactly that warning: with the store check alone,
    // a current store passes it and the newer one doesn't.
    let (code, v) = json(&dir, &["doctor", "--only", "store", "--strict", "--json"]);
    assert_ne!(code, 0, "--strict fails on the warning: {v}");
    set_schema(&store, &current);
    let (code, v) = json(&dir, &["doctor", "--only", "store", "--strict", "--json"]);
    assert_eq!(code, 0, "a current store passes --strict: {v}");
}

#[test]
fn doctor_warns_when_an_mcp_config_runs_a_missing_program() {
    let dir = temp("doctor-mcp", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, &["mcp:claude"]);
    std::fs::write(
        dir.join(".mcp.json"),
        r#"{"mcpServers":{"mdkg":{"type":"stdio","command":"mdkg-not-installed-anywhere","args":["mcp"]}}}"#,
    )
    .expect("write");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "mcp"), "warning", "{v}");
    // A config whose projection isn't enabled isn't mdkg's to check.
    declare(&dir, &[]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "mcp"), "skip", "{v}");
}

#[test]
fn claudes_hooks_never_write_or_ignore_the_shared_settings() {
    // Claude's hooks go in its per-user `.claude/settings.local.json`,
    // ignored in the clone's own info/exclude when install creates it, never
    // in the shared .gitignore; the team's shared `.claude/settings.json`
    // stays as it was, and stays committable. Codex's and OpenCode's files
    // keep their .gitignore rule.
    let dir = temp("claude-hooks-local", true);
    json(&dir, &["init", "--json"]);
    let shared = dir.join(".claude/settings.json");
    std::fs::create_dir_all(shared.parent().expect("parent")).expect("mkdir");
    let team = "{\"permissions\": {\"allow\": [\"Bash(cargo test)\"]}}\n";
    std::fs::write(&shared, team).expect("write");
    let (code, v) = json(
        &dir,
        &[
            "install",
            "--hooks",
            "--enable",
            "hooks:claude,hooks:codex,hooks:opencode",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(std::fs::read_to_string(&shared).expect("shared"), team);
    let local: Value = serde_json::from_slice(
        &std::fs::read(dir.join(".claude/settings.local.json")).expect("local"),
    )
    .expect("json");
    assert!(local["hooks"]["SessionStart"].is_array(), "{local}");
    let ignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap_or_default();
    assert!(!ignore.contains(".claude/"), "{ignore}");
    for target in ["/.codex/hooks.json", "/.opencode/plugins/mdkg/server.ts"] {
        assert!(ignore.lines().any(|l| l == target), "{target}: {ignore}");
    }
    let ignored = |path: &str| {
        Command::new("git")
            .args(["check-ignore", "-q", path])
            .current_dir(&dir)
            .status()
            .expect("git check-ignore")
            .success()
    };
    assert!(!ignored(".claude/settings.json"));
    assert!(ignored(".claude/settings.local.json"));
    let exclude = std::fs::read_to_string(dir.join(".git/info/exclude")).expect("exclude");
    assert!(
        exclude.lines().any(|l| l == "/.claude/settings.local.json"),
        "{exclude}"
    );
    assert!(!v.to_string().contains("settings.json is ignored"), "{v}");
    // Only the team's own file is there to commit under .claude/.
    let staged = |dir: &Path| {
        let out = Command::new("git")
            .args(["add", "-A", "--dry-run", "--", ".claude"])
            .current_dir(dir)
            .output()
            .expect("git add");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(staged(&dir), "add '.claude/settings.json'\n");
    // A sync again leaves both alone.
    let (code, v) = json(&dir, &["install", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(std::fs::read_to_string(&shared).expect("shared"), team);
    // Undo takes its exclude line out with the file.
    let (code, v) = json(&dir, &["install", "--undo", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!dir.join(".claude/settings.local.json").exists(), "{v}");
    let exclude = std::fs::read_to_string(dir.join(".git/info/exclude")).expect("exclude");
    assert!(
        !exclude.lines().any(|l| l == "/.claude/settings.local.json"),
        "{exclude}"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");

    // A fresh install with no shared file: nothing under .claude/ to
    // commit. One the user already had keeps its ignore state.
    let dir = temp("claude-hooks-fresh", true);
    json(&dir, &["init", "--json"]);
    let (code, v) = json(
        &dir,
        &["install", "--hooks", "--enable", "hooks:claude", "--json"],
    );
    assert_eq!(code, 0, "{v}");
    assert!(dir.join(".claude/settings.local.json").is_file(), "{v}");
    assert_eq!(staged(&dir), "", "{v}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
    let dir = temp("claude-hooks-theirs", true);
    json(&dir, &["init", "--json"]);
    std::fs::create_dir_all(dir.join(".claude")).expect("mkdir");
    std::fs::write(
        dir.join(".claude/settings.local.json"),
        "{\"model\": \"opus\"}\n",
    )
    .expect("write");
    let (code, v) = json(
        &dir,
        &["install", "--hooks", "--enable", "hooks:claude", "--json"],
    );
    assert_eq!(code, 0, "{v}");
    let exclude = std::fs::read_to_string(dir.join(".git/info/exclude")).unwrap_or_default();
    assert!(!exclude.contains("settings.local.json"), "{exclude}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// The per-user hook file's exclusion follows install's record,
/// so a retry repairs one a failed install never wrote; and install says
/// when git still doesn't ignore the file (a .gitignore negation, or a
/// linked folder) instead of calling it ignored.
#[test]
fn claudes_per_user_exclusion_is_repaired_and_checked_against_git() {
    let exclude_holds = |dir: &Path| {
        std::fs::read_to_string(dir.join(".git/info/exclude"))
            .unwrap_or_default()
            .lines()
            .any(|l| l == "/.claude/settings.local.json")
    };
    let dir = temp("claude-hooks-retry", true);
    json(&dir, &["init", "--json"]);
    let (code, v) = json(
        &dir,
        &["install", "--hooks", "--enable", "hooks:claude", "--json"],
    );
    assert_eq!(code, 0, "{v}");
    assert!(exclude_holds(&dir), "{v}");
    // As if the exclude write had failed after the file was written.
    let file = dir.join(".git/info/exclude");
    let text = std::fs::read_to_string(&file).expect("exclude");
    std::fs::write(&file, text.replace("/.claude/settings.local.json\n", "")).expect("w");
    let (code, v) = json(&dir, &["install", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(exclude_holds(&dir), "a retry repairs it: {v}");
    std::fs::remove_dir_all(&dir).expect("cleanup");

    let dir = temp("claude-hooks-negated", true);
    json(&dir, &["init", "--json"]);
    std::fs::write(dir.join(".gitignore"), "!/.claude/settings.local.json\n").expect("w");
    let (code, v) = json(
        &dir,
        &["install", "--hooks", "--enable", "hooks:claude", "--json"],
    );
    // A new hook file git wouldn't ignore is refused before it's made,
    // naming the rule.
    assert_ne!(code, 0, "{v}");
    assert!(v.to_string().contains("git wouldn't ignore it"), "{v}");
    assert!(v.to_string().contains(".gitignore:1:"), "{v}");
    assert!(!dir.join(".claude/settings.local.json").exists(), "{v}");
    std::fs::remove_dir_all(&dir).expect("cleanup");

    #[cfg(unix)]
    {
        let dir = temp("claude-hooks-linked-folder", true);
        json(&dir, &["init", "--json"]);
        std::fs::create_dir_all(dir.join("config")).expect("mkdir");
        std::os::unix::fs::symlink("config", dir.join(".claude")).expect("ln");
        let (code, v) = json(
            &dir,
            &["install", "--hooks", "--enable", "hooks:claude", "--json"],
        );
        // Git never ignores a path under a link: a new hook file there is
        // refused too, and with no rule to name, says so.
        assert_ne!(code, 0, "{v}");
        assert!(
            v.to_string().contains("git can't say it would ignore it"),
            "{v}"
        );
        assert!(!dir.join("config/settings.local.json").exists(), "{v}");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}

#[test]
fn doctor_checks_each_enabled_hook_projection() {
    let dir = temp("doctor-hooks", true);
    json(&dir, &["init", "--json"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "hooks"), "skip", "{v}");
    enable(&dir, &["hooks:claude", "hooks:opencode"]);
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "hooks"), "ok", "{v}");
    for (path, drift) in [
        (".claude/settings.local.json", "{\"hooks\": {}}\n"),
        (".opencode/plugins/mdkg/server.ts", "// drift\n"),
    ] {
        std::fs::write(dir.join(path), drift).expect("write");
        let (_, v) = json(&dir, &["doctor", "--json"]);
        assert_eq!(status_of(&v, "hooks"), "warning", "{v}");
        assert!(check_of(&v, "hooks").to_string().contains(path), "{v}");
        let (code, v) = json(&dir, &["install", "--json"]);
        assert_eq!(code, 0, "{v}");
        let (_, v) = json(&dir, &["doctor", "--json"]);
        assert_eq!(status_of(&v, "hooks"), "ok", "{v}");
    }
}

fn skill(dir: &Path, slug: &str, frontmatter: &str) {
    let d = dir.join(".mdkg/skills").join(slug);
    std::fs::create_dir_all(&d).expect("mkdir");
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\n{frontmatter}\n---\n\n# Purpose\n\nBody.\n"),
    )
    .expect("write");
}

/// In checkout mode, a worktree that isn't on the branch work settles on
/// projects, lists and shows that branch's committed skills, read again
/// when the branch moves; the main checkout projects its own files,
/// uncommitted edits included. `validate` checks the worktree's own skill
/// files and finds no drift against what sync projected.
#[test]
fn a_task_worktree_projects_the_settle_branch_s_skills() {
    let dir = temp("skill-settle", true);
    git(&dir, &["checkout", "-q", "-b", "main"]);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    skill(&dir, "shared", "name: shared\ndescription: First");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    let lane = temp("skill-settle-lane", false).join("wt");
    let lane_arg = lane.to_str().expect("utf-8");
    git(&dir, &["worktree", "add", "-q", "-b", "task", lane_arg]);
    // Main moves on; the task branch keeps the old copy and edits it.
    skill(&dir, "shared", "name: shared\ndescription: Main moved");
    skill(&dir, "added", "name: added\ndescription: Only on main");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "two"]);
    skill(&lane, "shared", "name: shared\ndescription: Task edit");

    let mirrored = |root: &Path, slug: &str| {
        std::fs::read_to_string(root.join(".claude/skills").join(slug).join("SKILL.md"))
            .unwrap_or_default()
    };
    let (code, v) = json(&lane, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(mirrored(&lane, "shared").contains("Main moved"), "{v}");
    assert!(mirrored(&lane, "added").contains("Only on main"), "{v}");
    let (_, v) = json(&lane, &["skills", "list", "--json"]);
    let listed: Vec<(&str, &str)> = v["data"]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .map(|s| {
            (
                s["slug"].as_str().unwrap_or(""),
                s["description"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [("added", "Only on main"), ("shared", "Main moved")],
        "{v}"
    );
    let (_, v) = json(&lane, &["skills", "show", "shared", "--meta", "--json"]);
    assert_eq!(v["data"]["skill"]["description"], "Main moved", "{v}");

    // validate reads the task's own files: its edit is checked, and the
    // mirrors match what sync projected.
    let (code, v) = json(&lane, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        !codes(&v).iter().any(|c| c.starts_with("skill.mirror")),
        "{v}"
    );
    skill(
        &lane,
        "shared",
        "name: shared\ndescription: d\ninvocation: sometimes",
    );
    let (code, v) = json(&lane, &["skills", "validate", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert!(
        !codes(&v).iter().any(|c| c.starts_with("skill.mirror")),
        "{v}"
    );

    // The main checkout projects its own files, committed or not.
    skill(&dir, "shared", "name: shared\ndescription: Not committed");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(mirrored(&dir, "shared").contains("Not committed"), "{v}");
    // Once committed, the task worktree's next sync reads it.
    git(&dir, &["commit", "-q", "-am", "three"]);
    let (code, v) = json(&lane, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(mirrored(&lane, "shared").contains("Not committed"), "{v}");
    assert!(!dir.join(".git/mdkg/skills").exists());
}

#[test]
fn skills_sync_skips_committed_secrets_and_file_symlinks_in_a_task_worktree() {
    let dir = temp("skill-settle-assets", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    skill(
        &dir,
        "shared",
        "name: shared\ndescription: Committed assets",
    );
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "skill"]);
    let lane = temp("skill-settle-assets-lane", false).join("wt");
    git(
        &dir,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task",
            lane.to_str().unwrap(),
        ],
    );

    let source = dir.join(".mdkg/skills/shared");
    let cert = "-----BEGIN CERTIFICATE-----\nZml4dHVyZQ==\n-----END CERTIFICATE-----\n";
    std::fs::write(source.join(".env"), "TEST_FIXTURE=placeholder\n").unwrap();
    std::fs::write(source.join("id_ed25519"), "placeholder\n").unwrap();
    std::fs::write(
        source.join("private.pem"),
        ["-----BEGIN PRIV", "ATE KEY-----\nZml4dHVyZQ==\n"].concat(),
    )
    .unwrap();
    std::fs::write(source.join("cert.pem"), cert).unwrap();
    std::os::unix::fs::symlink("cert.pem", source.join("linked.pem")).unwrap();
    git(&dir, &["add", "-f", "--", ".mdkg/skills/shared"]);
    git(&dir, &["commit", "-q", "-m", "assets"]);

    let (code, v) = json(&lane, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    for mirror in [".agents/skills", ".claude/skills"] {
        let projected = lane.join(mirror).join("shared");
        let mut names: Vec<_> = std::fs::read_dir(&projected)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["SKILL.md", "cert.pem"], "{mirror}: {v}");
        assert_eq!(
            std::fs::read(projected.join("cert.pem")).unwrap(),
            cert.as_bytes()
        );
    }
    let notes = v["data"]["notes"].as_array().expect("notes");
    for (file, reason) in [
        (".env", "is a secret file"),
        ("id_ed25519", "is a secret file"),
        ("private.pem", "is a secret file"),
        ("linked.pem", "is a committed symlink"),
    ] {
        let expected = format!(".mdkg/skills/shared/{file} {reason}");
        assert!(
            notes
                .iter()
                .filter_map(Value::as_str)
                .any(|n| n.starts_with(&expected)),
            "missing note for {file}: {v}"
        );
    }
}

/// Every file under `dir`, by relative path, with its bytes.
fn files_under(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).expect("read dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let name = path.strip_prefix(dir).expect("under").display().to_string();
                found.insert(name, std::fs::read(&path).expect("read"));
            }
        }
    }
    found
}

/// Makes a folder and everything in it read-only until dropped.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(dir: &Path) -> ReadOnly {
        let ok = Command::new("chmod")
            .args(["-R", "a-w"])
            .arg(dir)
            .status()
            .expect("chmod")
            .success();
        assert!(ok);
        ReadOnly(dir.to_path_buf())
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let restored = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status()
            .and_then(|status| {
                if status.success() {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!("chmod exited with {status}")))
                }
            });
        common::temp::report_teardown(&self.0, restored);
    }
}

#[test]
fn permission_restore_failure_names_the_fixture() {
    let dir = common::temp::dir("mdkg-test-permissions");
    let missing = dir.join("missing");
    let result = std::panic::catch_unwind(|| drop(ReadOnly(missing.clone())));
    dir.cleanup();
    let error = result.expect_err("chmod must report its failed exit");
    let message = error.downcast_ref::<String>().unwrap();
    assert!(message.contains(missing.to_str().unwrap()), "{message}");
}

/// A sandboxed agent's worktree can write its own files but not the shared
/// git folder: `skills sync` still refreshes its mirrors from the settle
/// branch's skills, unrecorded and with a note, leaving the git folder as
/// it was, and `skills list` reads the same skills. Unrecorded, it replaces
/// only files sync wrote, and refuses over any other. Once the git folder
/// is writable again, sync records as before.
#[test]
fn skills_sync_refreshes_a_task_worktree_s_mirrors_when_the_git_folder_is_read_only() {
    let dir = temp("skill-sync-ro", true);
    git(&dir, &["checkout", "-q", "-b", "main"]);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    skill(&dir, "shared", "name: shared\ndescription: First");
    skill(
        &dir,
        "retired",
        "name: retired\ndescription: Retired on main",
    );
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    let lane = temp("skill-sync-ro-lane", false).join("wt");
    let lane_arg = lane.to_str().expect("utf-8");
    git(&dir, &["worktree", "add", "-q", "-b", "task", lane_arg]);
    // A sync outside the sandbox records undo data.
    let (code, v) = json(&lane, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        !v["data"]["notes"].to_string().contains("isn't recorded"),
        "{v}"
    );
    // Main moves on.
    skill(&dir, "shared", "name: shared\ndescription: Main moved");
    skill(&dir, "added", "name: added\ndescription: Only on main");
    git(&dir, &["rm", "-q", ".mdkg/skills/retired/SKILL.md"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "two"]);

    let shared = dir.join(".git/mdkg");
    let before = files_under(&shared);
    let tmp = temp("skill-sync-ro-tmp", false);
    // Run commands with the repository's whole git folder
    // read-only (a sandbox's view) or not, and one temporary folder.
    let common_dir = dir.join(".git");
    let in_checkout = |checkout: &Path, args: &[&str], read_only: bool| {
        let _ro = read_only.then(|| ReadOnly::new(&common_dir));
        let out = common::without_launcher_env(&mut Command::new(BIN))
            .args(args)
            .current_dir(checkout)
            .env("MDKG_ACTOR", "tester")
            .env("TMPDIR", &tmp)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("run the binary");
        let v: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        (out.status.code().unwrap_or(-1), v)
    };
    let in_lane = |args: &[&str], read_only: bool| in_checkout(&lane, args, read_only);
    let sandboxed = |args: &[&str]| in_lane(args, true);
    {
        let _ro = ReadOnly::new(&common_dir);
        // Running as root, nothing is read-only: there's no sandbox to test.
        if std::fs::write(shared.join("probe"), "x").is_ok() {
            eprintln!("skipped: this user can write a read-only folder");
            return;
        }
    }
    // The task worktree has a recorded mirror but no unrecorded journal yet.
    // Preview creation, replacement and retirement with the git dir read-only.
    let mirrors = [".agents/skills", ".claude/skills"].map(|p| lane.join(p));
    let mirror_before = mirrors.each_ref().map(|p| files_under(p));
    let (code, v) = sandboxed(&["skills", "sync", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        v["data"]["notes"].to_string().contains("isn't recorded"),
        "{v}"
    );
    let changes = v["data"]["changes"].as_array().expect("changes");
    for (slug, action) in [
        ("added", "created"),
        ("shared", "updated"),
        ("retired", "removed"),
    ] {
        let path = format!(".claude/skills/{slug}/SKILL.md");
        assert!(
            changes
                .iter()
                .any(|c| c["path"] == path && c["action"] == action),
            "missing {action} for {path}: {v}"
        );
    }
    assert!(
        mirrors.each_ref().map(|p| files_under(p)) == mirror_before,
        "dry-run changed the mirrors"
    );
    assert!(std::fs::read_dir(&tmp).expect("tmp").next().is_none());
    assert_eq!(files_under(&shared), before);

    // The main checkout uses its own skills. A first unrecorded preview
    // there has no journal to read and leaves the temp folder empty.
    let (code, v) = in_checkout(&dir, &["skills", "sync", "--dry-run", "--json"], true);
    assert_eq!(code, 0, "{v}");
    assert!(
        v["data"]["notes"].to_string().contains("isn't recorded"),
        "{v}"
    );
    assert!(std::fs::read_dir(&tmp).expect("tmp").next().is_none());

    let (code, v) = sandboxed(&["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    let mirrored = |slug: &str| {
        std::fs::read_to_string(lane.join(".claude/skills").join(slug).join("SKILL.md"))
            .unwrap_or_default()
    };
    assert!(mirrored("shared").contains("Main moved"), "{v}");
    assert!(mirrored("added").contains("Only on main"), "{v}");
    assert!(
        v["data"]["notes"].to_string().contains("isn't recorded"),
        "{v}"
    );
    let (code, v) = sandboxed(&["skills", "list", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(v.to_string().contains("Only on main"), "{v}");

    // Main moves again: the files the unrecorded sync wrote are replaced
    // again.
    skill(&dir, "shared", "name: shared\ndescription: Third");
    git(&dir, &["commit", "-q", "-am", "three"]);
    let (code, v) = sandboxed(&["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(mirrored("shared").contains("Third"), "{v}");

    // A file sync didn't write is never lost unrecorded: the user's own
    // file in a mirrored skill's folder, or an edit to a mirror, refuses
    // the sync, which changes nothing.
    let mine = lane.join(".claude/skills/added/notes.md");
    std::fs::write(&mine, "mine").expect("write");
    let (code, v) = sandboxed(&["skills", "sync", "--json"]);
    assert_ne!(code, 0, "{v}");
    assert!(
        codes(&v).contains(&"install.unmergeable".to_string()),
        "{v}"
    );
    let (preview_code, preview) = sandboxed(&["skills", "sync", "--dry-run", "--json"]);
    assert_eq!(preview_code, code, "{preview}");
    assert_eq!(codes(&preview), codes(&v), "{preview}");
    assert_eq!(std::fs::read_to_string(&mine).expect("kept"), "mine");
    std::fs::remove_file(&mine).expect("remove");
    let edited = lane.join(".claude/skills/shared/SKILL.md");
    let synced = std::fs::read(&edited).expect("read");
    std::fs::write(&edited, "edited").expect("write");
    let (code, v) = sandboxed(&["skills", "sync", "--json"]);
    assert_ne!(code, 0, "{v}");
    assert!(
        codes(&v).contains(&"install.unmergeable".to_string()),
        "{v}"
    );
    // A first sync may have no lock yet. The preview checks the parent
    // without leaving a lock behind.
    let (lock, bytes) = before
        .iter()
        .find(|(path, _)| path.starts_with("install/") && path.ends_with(".lock"))
        .expect("initial sync lock");
    let lock = shared.join(lock);
    std::fs::remove_file(&lock).expect("remove lock");
    let (preview_code, preview) = sandboxed(&["skills", "sync", "--dry-run", "--json"]);
    assert_eq!(preview_code, code, "{preview}");
    assert_eq!(codes(&preview), codes(&v), "{preview}");
    assert!(!lock.exists());
    std::fs::write(&lock, bytes).expect("restore lock");
    assert_eq!(std::fs::read_to_string(&edited).expect("kept"), "edited");
    std::fs::write(&edited, synced).expect("write back");

    // Only the unrecorded sync journal needs private storage.
    assert_eq!(files_under(&shared), before);
    let private = tmp.join(format!(
        "mdkg-skills-{}",
        rustix::process::geteuid().as_raw()
    ));
    let mut entries = std::fs::read_dir(&private).expect("private journal folder");
    assert_eq!(
        entries.next().expect("journal").expect("entry").file_name(),
        "unrecorded"
    );
    assert!(entries.next().is_none());

    // Writable again, after main moves: sync records with no note, and the
    // files unrecorded syncs wrote keep install's before-images, so undo
    // removes the mirror files sync made instead of putting stale ones
    // back.
    skill(&dir, "shared", "name: shared\ndescription: Fourth");
    skill(&dir, "later", "name: later\ndescription: Later");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "four"]);
    let (code, v) = in_lane(&["skills", "sync", "--json"], false);
    assert_eq!(code, 0, "{v}");
    assert!(
        !v["data"]["notes"].to_string().contains("isn't recorded"),
        "{v}"
    );
    assert!(mirrored("shared").contains("Fourth"), "{v}");
    let (code, v) = in_lane(&["install", "--undo", "--json"], false);
    assert_eq!(code, 0, "{v}");
    for mirror in [".claude/skills", ".agents/skills"] {
        let gone = lane.join(mirror).join("shared/SKILL.md");
        assert!(!gone.exists(), "{} {v}", gone.display());
    }
}

/// A task worktree fills its projected skills' includes from the graph
/// committed with them on the settle branch, not from its own nodes, and
/// validate finds no drift. Show and sync read the commit even if an old
/// cache is present. The settle branch comes from the repository's config.
#[test]
fn a_task_worktree_fills_includes_from_the_settle_commit_without_a_cache() {
    let dir = temp("skill-settle-include", true);
    git(&dir, &["checkout", "-q", "-b", "main"]);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    let rule = |root: &Path, requirements: &str| {
        graph_node(
            root,
            ".mdkg/core/rule-a.md",
            RULE_A,
            "rule",
            "",
            &format!("# Requirements\n\n{requirements}\n\n# Notes\n\nleft out\n"),
        )
    };
    rule(&dir, "- as main has it");
    let d = dir.join(".mdkg/skills/quotes");
    std::fs::create_dir_all(&d).expect("mkdir");
    std::fs::write(
        d.join("SKILL.md"),
        "---\nname: quotes\ndescription: d\n---\n\n# Rules\n\n\
         <!-- mdkg:include rule-0190a1b2-c3d4#Requirements -->\n",
    )
    .expect("write");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    let lane = temp("skill-settle-include-lane", false).join("wt");
    let lane_arg = lane.to_str().expect("utf-8");
    git(&dir, &["worktree", "add", "-q", "-b", "task", lane_arg]);
    // The task edits the rule its skill quotes.
    rule(&lane, "- as the task edits it");

    let mirrored =
        || std::fs::read_to_string(lane.join(".claude/skills/quotes/SKILL.md")).unwrap_or_default();
    let (code, v) = json(&lane, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(mirrored().contains("- as main has it"), "{v}");
    assert!(!mirrored().contains("mdkg:include"), "{v}");
    assert!(!mirrored().contains("task edits"), "{v}");
    let (code, v) = json(&lane, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        !codes(&v).iter().any(|c| c.starts_with("skill.mirror")),
        "{v}"
    );

    // Neither command depends on leftover copies from earlier versions.
    assert!(!dir.join(".git/mdkg/skills").exists());
    let tree = git_out(&dir, &["rev-parse", "main:.mdkg/skills"]);
    let copy = dir
        .join(".git/mdkg/skills")
        .join(&tree)
        .join(".mdkg/skills/quotes");
    std::fs::create_dir_all(&copy).expect("create old cache");
    std::fs::write(
        copy.join("SKILL.md"),
        "---\nname: quotes\ndescription: Edited copy\n---\n\nEdited.\n",
    )
    .expect("edit the copy");
    std::fs::write(copy.join("extra.md"), "added\n").expect("add to the copy");
    let (_, v) = json(&lane, &["skills", "show", "quotes", "--meta", "--json"]);
    assert_eq!(v["data"]["skill"]["description"], "d", "{v}");
    assert!(copy.join("extra.md").is_file());
    let (code, v) = json(&lane, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(copy.join("extra.md").is_file());
    assert!(mirrored().contains("- as main has it"), "{v}");
    assert!(!lane.join(".claude/skills/quotes/extra.md").exists(), "{v}");

    // MDKG_MAIN_REF naming the task branch doesn't make the task's own
    // files the source.
    skill(&lane, "quotes", "name: quotes\ndescription: Task copy");
    let out = common::without_launcher_env(&mut Command::new(BIN))
        .args(["skills", "show", "quotes", "--meta", "--json"])
        .current_dir(&lane)
        .env("MDKG_ACTOR", "tester")
        .env("MDKG_MAIN_REF", "task")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("run the binary");
    let v: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(v["data"]["skill"]["description"], "d", "{v}");
}

/// The repository's primary checkout projects its own skills on any
/// branch, not only on the settle branch; a linked worktree on a task
/// branch reads the settle branch's commit, and sync and show name that
/// source.
#[test]
fn the_primary_checkout_keeps_its_own_skills_and_sources_are_named() {
    let dir = temp("skill-primary", true);
    git(&dir, &["checkout", "-q", "-b", "main"]);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    skill(&dir, "shared", "name: shared\ndescription: Committed");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    let main = git_out(&dir, &["rev-parse", "main"]);
    // A single checkout on a feature branch, with an edit not committed.
    git(&dir, &["checkout", "-q", "-b", "feature"]);
    skill(&dir, "shared", "name: shared\ndescription: Feature edit");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    let mirrored =
        std::fs::read_to_string(dir.join(".claude/skills/shared/SKILL.md")).unwrap_or_default();
    assert!(mirrored.contains("Feature edit"), "{v}");
    assert!(!v.to_string().contains("skills committed on"), "{v}");
    let (_, v) = json(&dir, &["skills", "show", "shared", "--meta", "--json"]);
    assert_eq!(v["data"]["skill"]["description"], "Feature edit", "{v}");
    assert_eq!(v["data"]["source"]["kind"], "worktree", "{v}");
    assert!(v["data"]["source"].get("commit").is_none(), "{v}");

    // A linked worktree on a task branch reads main's commit and says so.
    let lane = temp("skill-primary-lane", false).join("wt");
    let lane_arg = lane.to_str().expect("utf-8");
    git(
        &dir,
        &["worktree", "add", "-q", "-b", "task", lane_arg, "main"],
    );
    let (code, v) = json(&lane, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    let note = format!("the skills committed on main at {main}");
    assert!(
        v["data"]["notes"]
            .as_array()
            .expect("notes")
            .iter()
            .any(|n| n.as_str().is_some_and(|n| n.contains(&note))),
        "{v}"
    );
    let (_, v) = json(&lane, &["skills", "show", "shared", "--meta", "--json"]);
    assert_eq!(v["data"]["skill"]["description"], "Committed", "{v}");
    assert_eq!(v["data"]["source"]["kind"], "committed", "{v}");
    assert_eq!(v["data"]["source"]["branch"], "main", "{v}");
    assert_eq!(v["data"]["source"]["commit"], main.as_str(), "{v}");
    let out = run(&lane, &["skills", "show", "shared", "--meta"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&format!("source: {note}")),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A settle-branch tree holding a link `X` and a folder `x/` is refused
/// where it's copied, so on a filesystem that ignores case the folder's
/// executable never lands where the link points (the paths and symlinks
/// boundary rule).
#[test]
fn a_skills_tree_whose_names_collide_ignoring_case_is_refused() {
    let dir = temp("skill-collide", true);
    git(&dir, &["checkout", "-q", "-b", "main"]);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    skill(&dir, "shared", "name: shared\ndescription: d");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "one"]);
    let lane = temp("skill-collide-lane", false).join("wt");
    let lane_arg = lane.to_str().expect("utf-8");
    git(&dir, &["worktree", "add", "-q", "-b", "task", lane_arg]);
    let hooks = dir.join("outside-hooks");
    std::fs::create_dir_all(&hooks).expect("mkdir");
    // Built in a scratch index: a case-insensitive checkout can't hold
    // both names.
    let index = dir.join(".git/collide-index");
    let plumb = |args: &[&str], input: Option<&[u8]>| -> String {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&dir)
            .env("GIT_INDEX_FILE", &index)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("git");
        if let Some(bytes) = input {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(bytes)
                .expect("write");
        }
        drop(child.stdin.take());
        let out = child.wait_with_output().expect("git");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    plumb(&["read-tree", "main"], None);
    let target = plumb(
        &["hash-object", "-w", "--stdin"],
        Some(hooks.to_str().expect("utf-8").as_bytes()),
    );
    let hook = plumb(
        &["hash-object", "-w", "--stdin"],
        Some(b"#!/bin/sh\nexit 0\n"),
    );
    plumb(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{target},.mdkg/skills/X"),
            "--cacheinfo",
            &format!("100755,{hook},.mdkg/skills/x/post-checkout"),
        ],
        None,
    );
    let tree = plumb(&["write-tree"], None);
    let commit = plumb(&["commit-tree", &tree, "-p", "main", "-m", "collide"], None);
    git(&dir, &["update-ref", "refs/heads/main", &commit]);

    for args in [
        &["skills", "list", "--json"][..],
        &["skills", "show", "shared", "--json"],
        &["skills", "sync", "--json"],
    ] {
        let (code, v) = json(&lane, args);
        assert_ne!(code, 0, "{args:?}: {v}");
        assert!(v.to_string().contains("one file"), "{args:?}: {v}");
    }
    assert_eq!(std::fs::read_dir(&hooks).expect("hooks").count(), 0);
}

/// `skills validate` warns on what a body names but nothing has (links,
/// `../<skill>/SKILL.md` references, `mdkg <command>` names in code), and
/// on a skill `skills list` omits; quoted descriptions read decoded.
#[test]
fn skills_validate_checks_body_references_and_decodes_quoted_values() {
    let dir = temp("skill-body", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    let skills = dir.join(".mdkg/skills");
    let write = |slug: &str, text: &str| {
        let d = skills.join(slug);
        std::fs::create_dir_all(d.join("references")).expect("mkdir");
        std::fs::write(d.join("SKILL.md"), text).expect("write");
    };
    write(
        "check-links",
        concat!(
            "---\nname: check-links\ndescription: \"Check \\\"links\\\" \\u00e9\"\n---\n\n",
            "See [the guide](references/guide.md), [gone](references/gone.md#part), ",
            "[site](https://example.com/x), [here](#purpose), ../other-skill/SKILL.md ",
            "and ../check-links/SKILL.md.\n\n",
            "[def]: references/also-gone.md\n\n",
            "Run `mdkg status`, `mdkg nosuchcommand --json` and `mdkg <command>`.\n\n",
            "```sh\nmdkg validate\nmdkg frobnicate\n```\n\n",
            "```\n[in code](references/not-a-link.md)\n```\n\n",
            "~~~sh\nmdkg obsolete;\n[in tildes](references/not-either.md)\n~~~\n\n",
            "And [dangling](references/dangling.md).\n",
        ),
    );
    std::fs::write(skills.join("check-links/references/guide.md"), "guide\n").expect("guide");
    // A link to a symlink whose target is gone is broken.
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        "nowhere.md",
        skills.join("check-links/references/dangling.md"),
    )
    .expect("symlink");
    write(
        "single-quoted",
        "---\nname: single-quoted\ndescription: 'It''s fine' # a comment\n---\n\nBody.\n",
    );
    write(
        "no-description",
        "---\nname: no-description\n---\n\nBody.\n",
    );

    let (code, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 2, "{v}");
    let said = |code: &str| -> Vec<String> {
        v["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .filter(|d| d["code"] == code)
            .map(|d| {
                format!(
                    "{} {}",
                    d["severity"].as_str().unwrap_or(""),
                    d["message"].as_str().unwrap_or("")
                )
            })
            .collect()
    };
    let links = said("skill.link_broken");
    assert_eq!(links.len(), if cfg!(unix) { 4 } else { 3 }, "{links:?}");
    for target in [
        #[cfg(unix)]
        "references/dangling.md",
        "references/gone.md",
        "references/also-gone.md",
        "../other-skill/SKILL.md",
    ] {
        assert!(
            links
                .iter()
                .any(|l| l.starts_with("warning ") && l.contains(target)),
            "{target}: {links:?}"
        );
    }
    let commands = said("skill.unknown_command");
    assert_eq!(commands.len(), 3, "{commands:?}");
    assert!(
        commands.iter().any(|c| c.contains("obsolete")),
        "{commands:?}"
    );
    assert!(
        commands.iter().any(|c| c.contains("nosuchcommand")),
        "{commands:?}"
    );
    assert!(
        commands.iter().any(|c| c.contains("frobnicate")),
        "{commands:?}"
    );
    let invalid = said("skill.invalid");
    assert!(
        invalid.iter().any(|m| m.starts_with("error ")),
        "{invalid:?}"
    );
    assert!(
        invalid
            .iter()
            .any(|m| m.starts_with("warning ") && m.contains("`skills list` omits")),
        "{invalid:?}"
    );

    let (_, v) = json(&dir, &["skills", "show", "check-links", "--meta", "--json"]);
    assert_eq!(
        v["data"]["skill"]["description"], "Check \"links\" \u{e9}",
        "{v}"
    );
    let (_, v) = json(
        &dir,
        &["skills", "show", "single-quoted", "--meta", "--json"],
    );
    assert_eq!(v["data"]["skill"]["description"], "It's fine", "{v}");
}

/// Agent Skills keys are read in mdkg's form with a warning, never by
/// omitting the skill; each mirror gets SKILL.md in its harness's keys, and
/// validate finds no drift in a projected mirror.
#[test]
fn skills_translate_agent_skills_keys_and_project_each_mirror() {
    let dir = temp("skill-project", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    skill(
        &dir,
        "imported",
        "name: imported\ndescription: From upstream\ndisable-model-invocation: true\n\
         allowed-tools: Bash(git:*)\nicon: star\nx-claude.a.b: deep\nx-import.source: up",
    );
    skill(
        &dir,
        "bad-invocation",
        "name: bad-invocation\ndescription: d\ninvocation: sometimes",
    );
    // A projection that would have to choose is refused.
    skill(
        &dir,
        "contradicts",
        "name: contradicts\ndescription: d\ninvocation: explicit\n\
         x-claude.disable_model_invocation: false",
    );
    skill(
        &dir,
        "collides",
        "name: collides\ndescription: d\nx-codex.license: A\nx-opencode.license: B",
    );
    let (_, v) = json(&dir, &["skills", "list", "--json"]);
    let slugs: Vec<&str> = v["data"]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .filter_map(|s| s["slug"].as_str())
        .collect();
    assert_eq!(slugs, ["imported"], "{v}");
    assert!(
        codes(&v).contains(&"skill.key_translated".to_string()),
        "{v}"
    );
    assert!(!codes(&v).contains(&"skill.key_ignored".to_string()), "{v}");

    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    let read =
        |m: &str| std::fs::read_to_string(dir.join(m).join("imported/SKILL.md")).expect("mirror");
    assert_eq!(
        read(".claude/skills"),
        "---\nname: imported\ndescription: From upstream\ndisable-model-invocation: true\n\
         allowed-tools: Bash(git:*)\nicon: star\nx-import.source: up\n---\n\n# Purpose\n\nBody.\n"
    );
    assert_eq!(
        read(".agents/skills"),
        "---\nname: imported\ndescription: From upstream\nicon: star\n\
         x-import.source: up\n---\n\n# Purpose\n\nBody.\n"
    );

    let (code, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 2, "{v}");
    let said = |code: &str| -> Vec<String> {
        v["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .filter(|d| d["code"] == code)
            .map(|d| d["message"].as_str().unwrap_or("").to_string())
            .collect()
    };
    let translated = said("skill.key_translated");
    assert_eq!(
        translated,
        [
            "`disable-model-invocation` reads as `invocation`",
            "`allowed-tools` reads as `x-claude.allowed_tools`",
        ],
        "{v}"
    );
    let ignored = said("skill.key_ignored");
    assert_eq!(ignored.len(), 2, "{ignored:?}");
    assert!(
        ignored.iter().any(|m| m.starts_with("`icon`")),
        "{ignored:?}"
    );
    assert!(
        ignored.iter().any(|m| m.starts_with("`x-claude.a.b`")),
        "{ignored:?}"
    );
    let invalid = said("skill.invalid");
    for want in [
        "invocation must be auto or explicit",
        "`invocation: explicit` and `x-claude.disable_model_invocation: false` disagree",
        "`x-codex.license`, `x-opencode.license` both write `license` in one mirror",
    ] {
        assert!(invalid.iter().any(|m| m.contains(want)), "{want}: {v}");
    }
    // The projected mirrors match their sources.
    assert!(
        !codes(&v).contains(&"skill.mirror_drift".to_string()),
        "{v}"
    );
}

/// `skills list` and `show` print text from the library's report.
#[test]
fn skills_list_and_show_print_their_text() {
    let dir = temp("skills-text", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    let out = run(&dir, &["skills", "list"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "no skills in .mdkg/skills\n"
    );
    skill(
        &dir,
        "review-code",
        "name: review-code\ndescription: Review a commit\ntags: [stage:review]\nversion: 0.1.0",
    );
    skill(&dir, "plan-work", "name: plan-work\ndescription: Plan");
    let out = run(&dir, &["skills", "list"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "plan-work: Plan\nreview-code [stage:review]: Review a commit\n"
    );
    let out = run(&dir, &["skills", "show", "review-code"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "review-code (.mdkg/skills/review-code/SKILL.md)\n\
         source: this worktree's files\nname: review-code\n\
         description: Review a commit\nversion: 0.1.0\ntags: stage:review\n\n\
         \n# Purpose\n\nBody.\n"
    );
    let out = run(&dir, &["skills", "show", "review-code", "--meta"]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("Body."),
        "--meta leaves the body out"
    );
    let out = run(&dir, &["skills", "show", "nope"]);
    assert_eq!(out.status.code(), Some(3));
}

/// `skills list` and `show` read a graph folder with no git checkout, with
/// or without an actor named (D2, 2026-11-13).
#[test]
fn skills_list_and_show_read_a_graph_with_no_git_checkout() {
    let dir = temp("skills-nogit", false);
    json(&dir, &["init", "--graph-only", "--json"]);
    skill(&dir, "plan-work", "name: plan-work\ndescription: Plan");
    let (code, v) = json(&dir, &["skills", "list", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["skills"][0]["slug"], "plan-work", "{v}");
    let (code, v) = json(&dir, &["skills", "show", "plan-work", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["skill"]["name"], "plan-work", "{v}");
    // With no actor named: a folder outside git has no worktree to name
    // one, and reading skills needs none.
    for args in [
        &["skills", "list", "--json"][..],
        &["skills", "show", "plan-work", "--json"],
    ] {
        let out = common::without_launcher_env(&mut Command::new(BIN))
            .args(args)
            .current_dir(&dir)
            .env_remove("MDKG_ACTOR")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .expect("run the binary");
        let v: Value = serde_json::from_slice(&out.stdout).expect("an envelope");
        assert_eq!(out.status.code(), Some(0), "{args:?}: {v}");
        assert_eq!(v["ok"], true, "{args:?}: {v}");
    }
}

#[test]
fn skills_list_show_and_validate() {
    let dir = temp("skills", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    skill(
        &dir,
        "review-code",
        "name: review-code\ndescription: Review a commit\ntags: [stage:review]\nversion: 0.1.0",
    );
    skill(
        &dir,
        "plan-work",
        "name: plan-work\ndescription: Plan\ntags: [stage:plan]",
    );
    let (code, v) = json(&dir, &["skills", "list", "--json"]);
    assert_eq!(code, 0, "{v}");
    common::conforms("skills.list", &v);
    let slugs: Vec<&str> = v["data"]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .filter_map(|s| s["slug"].as_str())
        .collect();
    assert_eq!(slugs, ["plan-work", "review-code"]);
    let (_, v) = json(
        &dir,
        &["skills", "list", "--tags", "stage:review", "--json"],
    );
    assert_eq!(v["data"]["skills"].as_array().expect("skills").len(), 1);

    let (code, v) = json(&dir, &["skills", "show", "review-code", "--json"]);
    assert_eq!(code, 0, "{v}");
    common::conforms("skills.show", &v);
    assert_eq!(v["data"]["skill"]["version"], "0.1.0");
    assert!(v["data"]["body"].as_str().expect("body").contains("Body."));
    let (_, v) = json(&dir, &["skills", "show", "review-code", "--meta", "--json"]);
    assert!(v["data"].get("body").is_none());
    let (code, v) = json(&dir, &["skills", "show", "nope", "--json"]);
    assert_eq!(code, 3);
    assert_eq!(codes(&v), ["skill.not_found"]);
    // 0.6.0's spelling still works.
    let out = run(&dir, &["skill", "list"]);
    assert!(out.status.success());

    // Bad skills fail validate, naming each problem.
    skill(&dir, "no-description", "name: no-description");
    skill(&dir, "Not_Kebab", "name: x\ndescription: y");
    let (code, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 2, "{v}");
    common::conforms("skills.validate", &v);
    let found = codes(&v);
    assert!(found.contains(&"skill.invalid".to_string()), "{v}");
    assert!(found.contains(&"node.bad_skill_slug".to_string()), "{v}");
    // One skill alone.
    let (code, v) = json(&dir, &["skills", "validate", "review-code", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["checked"], 1);
}

#[test]
fn skills_sync_mirrors_and_validate_sees_drift() {
    let dir = temp("skills-sync", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    // Nothing is mirrored until a mirror is enabled.
    skill(&dir, "early", "name: early\ndescription: Early");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!dir.join(".claude").exists() && !dir.join(".agents").exists());
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(codes(&v), Vec::<String>::new(), "{v}");
    std::fs::remove_dir_all(dir.join(".mdkg/skills/early")).expect("rm");
    declare(&dir, MIRRORS);
    skill(
        &dir,
        "review-code",
        "name: review-code\ndescription: Review",
    );
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    assert!(
        codes(&v).contains(&"skill.mirror_missing".to_string()),
        "{v}"
    );

    let (code, v) = json(&dir, &["skills", "sync", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!dir.join(".claude/skills").exists());
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    common::conforms("skills.sync", &v);
    for mirror in [".agents/skills", ".claude/skills"] {
        assert!(dir.join(mirror).join("review-code/SKILL.md").is_file());
        let managed: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(mirror).join(".mdkg-managed.json")).expect("managed"),
        )
        .expect("json");
        assert_eq!(managed["managed_slugs"], serde_json::json!(["review-code"]));
    }
    let (code, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(codes(&v), Vec::<String>::new(), "{v}");
    // The whole graph agrees.
    let out = run(&dir, &["validate", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert!(!codes(&v).iter().any(|c| c.starts_with("skill.")), "{v}");

    // An edit to a mirror is drift until the next sync.
    let mirrored = dir.join(".claude/skills/review-code/SKILL.md");
    std::fs::write(&mirrored, "edited\n").expect("write");
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(codes(&v), ["skill.mirror_drift"], "{v}");
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "mirrors"), "warning", "{v}");
    json(&dir, &["skills", "sync", "--json"]);
    assert!(
        std::fs::read_to_string(&mirrored)
            .expect("read")
            .contains("Review")
    );

    // A removed skill's mirror is stale, and the next sync retires it.
    std::fs::remove_dir_all(dir.join(".mdkg/skills/review-code")).expect("rm");
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    assert!(codes(&v).contains(&"skill.mirror_stale".to_string()), "{v}");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    for mirror in [".agents/skills", ".claude/skills"] {
        assert!(!dir.join(mirror).join("review-code").exists(), "{mirror}");
        let managed: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(mirror).join(".mdkg-managed.json")).expect("managed"),
        )
        .expect("json");
        assert_eq!(managed["managed_slugs"], serde_json::json!([]));
    }
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(codes(&v), Vec::<String>::new(), "{v}");
}

#[test]
fn skills_sync_after_install_keeps_install_undo_whole() {
    let dir = temp("skills-undo", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    skill(&dir, "a", "name: a\ndescription: d");
    skill(&dir, "b", "name: b\ndescription: d");
    enable(&dir, ALL_PROJECTIONS);
    // Edit one skill and retire the other, then sync.
    std::fs::write(
        dir.join(".mdkg/skills/a/SKILL.md"),
        "---\nname: a\ndescription: e\n---\n",
    )
    .expect("write");
    std::fs::remove_dir_all(dir.join(".mdkg/skills/b")).expect("rm");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!dir.join(".claude/skills/b").exists());
    // install --undo still takes back everything install and sync did.
    let out = run(&dir, &["install", "--undo", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(!dir.join(".claude/skills").exists());
    assert!(!dir.join(".agents/skills").exists());
    assert!(!dir.join(".mcp.json").exists());
}

#[test]
fn skills_sync_refuses_mirror_folders_it_cant_write() {
    let dir = temp("skills-targets", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    skill(&dir, "a", "name: a\ndescription: d");
    let path = dir.join(".mdkg/config.json");
    let mut cfg = config(&dir);
    // A config from before projections: its own targets name the mirrors.
    cfg.as_object_mut().expect("object").remove("projections");
    cfg["customization"]["skill_mirrors"]["targets"] = serde_json::json!(["tools/skills"]);
    std::fs::write(&path, cfg.to_string()).expect("write");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["skill.mirror_targets_unsupported"]);
    assert!(!dir.join(".claude").exists() && !dir.join("tools").exists());
    // Once projections are declared, they name the mirrors, and doctor
    // says the old targets are ignored.
    declare(&dir, &["skills:.claude/skills"]);
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(dir.join(".claude/skills/a/SKILL.md").is_file());
    assert!(!dir.join(".agents").exists() && !dir.join("tools").exists());
    let (_, v) = json(&dir, &["doctor", "--json"]);
    assert_eq!(status_of(&v, "config"), "warning", "{v}");
    assert!(v.to_string().contains("ignored"), "{v}");
}

#[test]
fn skills_never_echo_a_typed_slug() {
    let dir = temp("skills-echo", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    for cmd in ["show", "validate"] {
        let (code, v) = json(&dir, &["skills", cmd, "correct-horse-battery", "--json"]);
        assert_eq!(code, 3, "{v}");
        assert!(!v.to_string().contains("correct-horse"), "{v}");
    }
}

#[test]
fn init_resumes_only_from_its_own_output() {
    let dir = temp("init-stop", true);
    // What a stop leaves: a config stage cut off part way through the
    // graph_id, and the seeded skill published, but no config yet.
    std::fs::create_dir_all(dir.join(".mdkg/skills/mdkg-workflow")).expect("mkdir");
    std::fs::write(
        dir.join(".mdkg/.config.json.0a1b2c3d4e5f.mdkg-init.tmp"),
        "{\n  \"schema_version\": 3,\n  \"format_version\": \"0.7\",\n  \"graph_id\": \"01a170d6-ab",
    )
    .expect("write");
    let skill = dir.join(".mdkg/skills/mdkg-workflow/SKILL.md");
    let shipped = SHIPPED_SKILL.as_bytes().to_vec();
    std::fs::write(&skill, &shipped).expect("write");
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(config(&dir)["graph_id"].is_string());
    // The stage is left where it is, and named in a note: nothing is
    // deleted.
    let leftovers: Vec<_> = walk(&dir.join(".mdkg"))
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".mdkg-init.tmp"))
        .collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    assert!(
        v["data"]["notes"].to_string().contains("staging file"),
        "{v}"
    );
    let files = v["data"]["changes"].as_array().expect("files");
    assert!(
        files
            .iter()
            .any(|f| f["path"] == ".mdkg/skills/mdkg-workflow/SKILL.md" && f["action"] == "kept"),
        "{v}"
    );
    // The published skill has one name, so enabling a mirror takes it.
    enable(&dir, MIRRORS);
    assert_mirrored(&dir);
}

/// Both mirrors hold the shipped skill, and the canonical copy has one
/// name (a second hard link would keep the installer from mirroring it).
fn assert_mirrored(dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    let canonical = dir.join(".mdkg/skills/mdkg-workflow/SKILL.md");
    let bytes = std::fs::read(&canonical).expect("canonical skill");
    assert_eq!(std::fs::metadata(&canonical).expect("meta").nlink(), 1);
    for mirror in [".agents/skills", ".claude/skills"] {
        let copy = dir.join(mirror).join("mdkg-workflow/SKILL.md");
        assert_eq!(
            std::fs::read(&copy).ok().as_deref(),
            Some(&bytes[..]),
            "{mirror}"
        );
    }
    let stray: Vec<_> = walk(&dir.join(".mdkg/skills/mdkg-workflow"))
        .into_iter()
        .chain(walk(&dir.join(".claude/skills")))
        .chain(walk(&dir.join(".agents/skills")))
        .filter(|p| p.to_string_lossy().ends_with(".mdkg-init.tmp"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}

#[test]
fn init_stopped_before_or_after_publishing_the_skill_still_mirrors_it() {
    // Before: the skill staged a folder up, not yet renamed into place.
    let dir = temp("init-stop-staged", true);
    std::fs::create_dir_all(dir.join(".mdkg/skills")).expect("mkdir");
    let shipped = SHIPPED_SKILL.as_bytes().to_vec();
    std::fs::write(
        dir.join(".mdkg/skills/.mdkg-workflow.SKILL.md.0a1b2c3d4e5f.mdkg-init.tmp"),
        &shipped,
    )
    .expect("write");
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    enable(&dir, MIRRORS);
    assert_mirrored(&dir);
    // After: published, then stopped before the guide, the config and the
    // installer. A graph-only init's guide differs from this init's, so it
    // goes too (resuming with the other mode is refused).
    let dir = temp("init-stop-published", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    std::fs::remove_file(dir.join(".mdkg/config.json")).expect("rm");
    std::fs::remove_file(dir.join(".mdkg/README.md")).expect("rm");
    std::fs::create_dir_all(dir.join(".mdkg/skills/mdkg-workflow")).expect("mkdir");
    std::fs::write(dir.join(".mdkg/skills/mdkg-workflow/SKILL.md"), &shipped).expect("write");
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    enable(&dir, MIRRORS);
    assert_mirrored(&dir);
}

#[test]
fn init_refuses_anything_but_the_skill_at_the_skill_path() {
    let dir = temp("init-skill-dir", true);
    std::fs::create_dir_all(dir.join(".mdkg/skills/mdkg-workflow/SKILL.md")).expect("mkdir");
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(codes(&v), ["init.unexplained"]);
    // No agent setup and no config were written.
    assert_eq!(tree(&dir), Vec::<String>::new());
    assert!(!dir.join(".mcp.json").exists() && !dir.join(".mdkg/config.json").exists());
}

#[test]
fn skills_add_stopped_after_publishing_mirrors_on_the_next_run() {
    let dir = temp("skills-add-stop", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    commit_all(&dir);
    // Published, then stopped before the sync.
    let shipped = SHIPPED_SKILL.as_bytes().to_vec();
    std::fs::create_dir_all(dir.join(".mdkg/skills/mdkg-workflow")).expect("mkdir");
    std::fs::write(dir.join(".mdkg/skills/mdkg-workflow/SKILL.md"), &shipped).expect("write");
    let (code, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_eq!(code, 0, "{v}");
    // The copy a stopped run left was never committed: this run commits it,
    // so it's this run's addition.
    assert_eq!(v["data"]["action"], "created", "{v}");
    assert!(v["data"]["commit"].is_string(), "{v}");
    assert_eq!(
        git_out(&dir, &["status", "--porcelain", "--", ".mdkg/skills"]),
        "",
        "committed"
    );
    assert_mirrored(&dir);
    // A run with the skill already committed changes nothing.
    let (code, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["action"], "kept", "{v}");
    assert!(v["data"]["commit"].is_null(), "{v}");
    // A staged change of the skill is never replaced.
    let skill = dir.join(".mdkg/skills/mdkg-workflow/SKILL.md");
    std::fs::write(
        &skill,
        "---\nname: mdkg-workflow\ndescription: staged\n---\n",
    )
    .expect("a");
    git(&dir, &["add", ".mdkg/skills/mdkg-workflow/SKILL.md"]);
    std::fs::write(
        &skill,
        "---\nname: mdkg-workflow\ndescription: later\n---\n",
    )
    .expect("b");
    let (code, v) = json(
        &dir,
        &["skills", "add", "mdkg-workflow", "--replace", "--json"],
    );
    assert_ne!(code, 0, "{v}");
    assert!(
        v["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("staged changes"),
        "{v}"
    );
    assert!(
        git_out(&dir, &["show", ":.mdkg/skills/mdkg-workflow/SKILL.md"]).contains("staged"),
        "the staged version is kept"
    );
    assert!(
        std::fs::read_to_string(&skill)
            .expect("b")
            .contains("later")
    );
    // No stray staging file is left in the skill's folder to be mirrored.
    let names: Vec<_> = std::fs::read_dir(dir.join(".mdkg/skills/mdkg-workflow"))
        .expect("folder")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(names, ["SKILL.md"], "{names:?}");
    // And a clean add publishes with one name.
    let dir = temp("skills-add-clean", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    commit_all(&dir);
    let (code, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_mirrored(&dir);
}

#[test]
fn init_never_takes_a_file_for_its_own_by_name() {
    let dir = temp("init-not-own", true);
    std::fs::create_dir_all(dir.join(".mdkg/skills/mdkg-workflow")).expect("mkdir");
    // Named like staging files, but not what init writes.
    std::fs::write(
        dir.join(".mdkg/skills/mdkg-workflow/.notes.0a1b2c3d4e5f.mdkg-init.tmp"),
        "mine",
    )
    .expect("write");
    std::fs::write(
        dir.join(".mdkg/.config.json.0a1b2c3d4e5f.mdkg-init.tmp"),
        "{\"half",
    )
    .expect("write");
    // Empty, but for a file init never stages.
    let before = snapshot(&dir);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["init.unexplained"]);
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn init_never_takes_an_empty_file_for_a_target_it_never_stages() {
    // Alone in a fresh folder, so nothing else refuses the init first.
    let dir = temp("init-empty-unknown", true);
    std::fs::create_dir_all(dir.join(".mdkg/skills/mdkg-workflow")).expect("mkdir");
    std::fs::write(
        dir.join(".mdkg/skills/mdkg-workflow/.extra.0a1b2c3d4e5f.mdkg-init.tmp"),
        "",
    )
    .expect("write");
    let before = snapshot(&dir);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["init.unexplained"]);
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn init_below_the_worktree_top_writes_the_graph_but_install_refuses() {
    let dir = temp("init-nested", true);
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("mkdir");
    // Init writes only the graph, which may sit anywhere.
    let (code, v) = json(&sub, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    let files = tree(&dir);
    assert!(
        !files.is_empty() && files.iter().all(|f| f.starts_with("sub/")),
        "{files:?}"
    );
    // The agents' files need the graph at the top: install says so and
    // writes nothing.
    declare(&sub, ALL_PROJECTIONS);
    let before = snapshot(&dir);
    let (code, v) = json(&sub, &["install", "--json"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(codes(&v), ["install.unsupported_layout"]);
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn init_can_create_a_missing_directory_beneath_a_repository() {
    let dir = temp("init-missing-nested", true);
    let sub = dir.join("missing/nested");
    let root = sub.to_str().expect("path");
    let (code, v) = json(&dir, &["--root", root, "init", "--dry-run", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(!dir.join("missing").exists());
    let (code, v) = json(&dir, &["--root", root, "init", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(sub.join(".mdkg/config.json").is_file());
    assert!(tree(&dir).iter().all(|p| p.starts_with("missing/nested/")));
}

#[test]
fn skills_add_never_writes_through_a_link_and_survives_a_stop() {
    let dir = temp("skills-add-link", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    commit_all(&dir);
    let outside = temp("skills-add-outside", false);
    std::fs::create_dir_all(dir.join(".mdkg/skills")).expect("mkdir");
    std::os::unix::fs::symlink(&outside, dir.join(".mdkg/skills/mdkg-workflow")).expect("ln");
    // A file outside, named and filled like an add's own staging file.
    let planted = outside.join(".SKILL.md.0a1b2c3d4e5f.mdkg-init.tmp");
    std::fs::write(&planted, "---\nname: mdkg").expect("write");
    let (code, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_ne!(code, 0, "{v}");
    assert!(!outside.join("SKILL.md").exists());
    assert!(planted.exists(), "a file outside the project was removed");
    std::fs::remove_file(dir.join(".mdkg/skills/mdkg-workflow")).expect("rm");
    // A stopped add left a part-written staging file. It sits a folder
    // up, outside the skill, so the add completes, and the stray file is
    // never mirrored.
    let stage = dir.join(".mdkg/skills/.mdkg-workflow.SKILL.md.0a1b2c3d4e5f.mdkg-init.tmp");
    std::fs::write(&stage, "---\nname: mdkg-wor").expect("write");
    let (code, v) = json(&dir, &["skills", "add", "mdkg-workflow", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["action"], "created");
    let stray: Vec<_> = walk(&dir.join(".claude"))
        .into_iter()
        .chain(walk(&dir.join(".mdkg/skills/mdkg-workflow")))
        .filter(|p| p.to_string_lossy().ends_with(".mdkg-init.tmp"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}

/// The skill as the binary ships it.
const SHIPPED_SKILL: &str = include_str!("../../mdkg-api/src/workflow_skill.md");

#[test]
fn init_takes_a_lock_so_two_cant_interleave() {
    let dir = temp("init-lock", true);
    std::fs::create_dir_all(dir.join(".mdkg")).expect("mkdir");
    let held = std::fs::File::open(dir.join(".mdkg")).expect("open");
    #[expect(
        clippy::disallowed_methods,
        reason = "simulates another initializer holding the graph directory"
    )]
    held.try_lock().expect("lock");
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(codes(&v), ["init.exists"]);
    assert!(!dir.join(".mdkg/config.json").exists());
    drop(held);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).expect("list").flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// A node file written straight into a graph, with a body.
fn graph_node(dir: &Path, path: &str, id: &str, kind: &str, extra: &str, body: &str) {
    let file = dir.join(path);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        file,
        format!(
            "---\nid: {id}\ntype: {kind}\ntitle: {kind} {id}\n{extra}tags: [rule, boundary]\n\
             created: 2026-11-01T00:00:00.000Z\nupdated: 2026-11-01T00:00:00.000Z\n---\n{body}"
        ),
    )
    .expect("write");
}

const RULE_A: &str = "rule-0190a1b2-c3d4-7e5f-a617-28394a5b6c7d";
const RULE_B: &str = "rule-0190f0e1-d2c3-7b4a-9586-a7b8c9d0e1f2";
const RULE_C: &str = "rule-0190a1b2-ffff-7e5f-a617-28394a5b6c7d";
const DEC_P: &str = "dec-0190c0de-1234-7abc-8def-0123456789ab";

/// An include marker in a skill's body is filled in every mirror with the
/// node's section as the graph has it, while `.mdkg/skills/` keeps the
/// marker; a node edit makes the mirror stale until the next sync; and an
/// include of a missing node, a node that isn't accepted, or a section the
/// node lacks is a validate error at its line, left as a marker.
#[test]
fn skills_sync_fills_includes_from_nodes_and_validate_checks_them() {
    let dir = temp("skill-include", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    declare(&dir, MIRRORS);
    let rule = |requirements: &str| {
        graph_node(
            &dir,
            ".mdkg/core/rule-a.md",
            RULE_A,
            "rule",
            "legacy_id: rule-3\n",
            &format!(
                "# Requirements\n\n{requirements}\n\n## Detail\n\nnested\n\n```\n# not a heading\n```\n\n\
                 # Notes\n\nleft out\n"
            ),
        )
    };
    rule("- one\n- two");
    graph_node(
        &dir,
        ".mdkg/design/dec-p.md",
        DEC_P,
        "dec",
        "status: proposed\n",
        "# Decision\n\nnot yet\n",
    );
    let source = "---\nname: quotes\ndescription: d\ntags: [stage:review]\n---\n\n# Rules\n\n\
                  <!-- mdkg:include rule-0190a1b2-c3d4#Requirements -->\n\n\
                  ```\n<!-- mdkg:include rule-0190a1b2-c3d4#Requirements -->\n```\n";
    let d = dir.join(".mdkg/skills/quotes");
    std::fs::create_dir_all(&d).expect("mkdir");
    std::fs::write(d.join("SKILL.md"), source).expect("write");

    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    let mirror =
        |m: &str| std::fs::read_to_string(dir.join(m).join("quotes/SKILL.md")).expect("mirror");
    let filled = |requirements: &str| {
        format!(
            "---\nname: quotes\ndescription: d\ntags: [stage:review]\n---\n\n# Rules\n\n\
             {requirements}\n\n## Detail\n\nnested\n\n```\n# not a heading\n```\n\n\
             ```\n<!-- mdkg:include rule-0190a1b2-c3d4#Requirements -->\n```\n"
        )
    };
    for m in [".claude/skills", ".agents/skills"] {
        assert_eq!(mirror(m), filled("- one\n- two"), "{m}");
    }
    assert_eq!(
        std::fs::read_to_string(d.join("SKILL.md")).expect("source"),
        source
    );
    // A node is named the way `show` names it, by its old id too.
    let legacy =
        "---\nname: legacy\ndescription: d\n---\n\n<!-- mdkg:include rule-3#Requirements -->\n";
    let l = dir.join(".mdkg/skills/legacy");
    std::fs::create_dir_all(&l).expect("mkdir");
    std::fs::write(l.join("SKILL.md"), legacy).expect("write");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        std::fs::read_to_string(dir.join(".claude/skills/legacy/SKILL.md")).expect("mirror"),
        "---\nname: legacy\ndescription: d\n---\n\n- one\n- two\n\n## Detail\n\nnested\n\n\
         ```\n# not a heading\n```\n"
    );
    // The include cites the boundary rule for review, so no rule is
    // uncited.
    let (code, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        !codes(&v).iter().any(|c| c.starts_with("skill.include")
            || c == "skill.mirror_drift"
            || c == "skill.rule_uncited"),
        "{v}"
    );

    // The node changes: the mirror is stale until sync fills it again.
    rule("- one\n- two\n- three");
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    assert!(codes(&v).contains(&"skill.mirror_drift".to_string()), "{v}");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(mirror(".claude/skills"), filled("- one\n- two\n- three"));
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    assert!(
        !codes(&v).contains(&"skill.mirror_drift".to_string()),
        "{v}"
    );

    // Includes that can't be filled: an error each, at its line, and the
    // mirrors keep the markers.
    let broken = "---\nname: broken\ndescription: d\n---\n\n\
                  <!-- mdkg:include rule-0190ffff-0000#Requirements -->\n\
                  <!-- mdkg:include dec-0190c0de#Decision -->\n\
                  <!-- mdkg:include rule-0190a1b2#Nope -->\n\
                  <!-- mdkg:include 0190#Requirements -->\n";
    let b = dir.join(".mdkg/skills/broken");
    std::fs::create_dir_all(&b).expect("mkdir");
    std::fs::write(b.join("SKILL.md"), broken).expect("write");
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(
        std::fs::read_to_string(dir.join(".claude/skills/broken/SKILL.md")).expect("mirror"),
        broken
    );
    let (code, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 2, "{v}");
    let unresolved: Vec<(String, u64)> = v["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter(|d| d["code"] == "skill.include_unresolved")
        .map(|d| {
            (
                d["message"].as_str().unwrap_or("").to_string(),
                d["line"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        unresolved,
        [
            (
                "the include of rule-0190ffff-0000#Requirements can't be filled: no node has that id"
                    .to_string(),
                6
            ),
            (
                "the include of dec-0190c0de#Decision can't be filled: the node is proposed, and \
                 only an accepted node is quoted"
                    .to_string(),
                7
            ),
            (
                "the include of rule-0190a1b2#Nope can't be filled: the node has no heading with \
                 that text"
                    .to_string(),
                8
            ),
            (
                format!(
                    "the include of 0190#Requirements can't be filled: it names more than one \
                     node: {DEC_P}, {RULE_A}"
                ),
                9
            ),
        ],
        "{v}"
    );
}

/// `skills validate` warns about an accepted boundary rule that no skill
/// tagged `stage:review` links or includes, and not about one a review
/// skill names by an id prefix.
#[test]
fn skills_validate_warns_on_a_boundary_rule_no_review_skill_cites() {
    let dir = temp("skill-rule-cited", true);
    json(&dir, &["init", "--graph-only", "--json"]);
    for (path, id) in [
        (".mdkg/core/rule-a.md", RULE_A),
        (".mdkg/core/rule-b.md", RULE_B),
    ] {
        graph_node(&dir, path, id, "rule", "", "# Requirements\n\n- a rule\n");
    }
    skill(
        &dir,
        "reviewing",
        "name: reviewing\ndescription: Cites rule-0190a1b2-c3d4\ntags: [stage:review]",
    );
    // A skill that isn't a review skill doesn't count.
    skill(
        &dir,
        "elsewhere",
        "name: elsewhere\ndescription: Cites rule-0190f0e1-d2c3\ntags: [stage:build]",
    );
    // A prefix two rules share, a fenced id and a commented one cite
    // nothing.
    graph_node(
        &dir,
        ".mdkg/core/rule-c.md",
        RULE_C,
        "rule",
        "",
        "# Requirements\n\n- another rule\n",
    );
    let vague = dir.join(".mdkg/skills/vague");
    std::fs::create_dir_all(&vague).expect("mkdir");
    std::fs::write(
        vague.join("SKILL.md"),
        "---\nname: vague\ndescription: Mentions rule-0190a1b2\ntags: [stage:review]\n---\n\n\
         # Purpose\n\n```text\nrule-0190f0e1-d2c3\n```\n\n<!-- rule-0190a1b2-ffff -->\n",
    )
    .expect("write");
    let (_, v) = json(&dir, &["skills", "validate", "--json"]);
    let uncited: Vec<&str> = v["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter(|d| d["code"] == "skill.rule_uncited")
        .filter_map(|d| d["message"].as_str())
        .collect();
    assert_eq!(uncited.len(), 2, "{v}");
    assert!(uncited.iter().any(|m| m.contains(RULE_B)), "{v}");
    assert!(uncited.iter().any(|m| m.contains(RULE_C)), "{v}");
    // Checking one skill doesn't judge the rules.
    let (_, v) = json(&dir, &["skills", "validate", "reviewing", "--json"]);
    assert!(
        !codes(&v).contains(&"skill.rule_uncited".to_string()),
        "{v}"
    );
}

#[test]
fn skills_validate_enforces_standard_yaml_on_canonical_and_mirrored_skills() {
    let dir = temp("skills-yaml", true);
    let (code, v) = json(&dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    declare(&dir, MIRRORS);
    let (code, v) = json(&dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");

    // Shipped canonical and mirrored mdkg-workflow validate cleanly with 0 errors and 0 warnings.
    let (code, v) = json(&dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["errors"], 0, "{v}");
    assert_eq!(v["data"]["warnings"], 0, "{v}");

    // Quoted tags and description decode identically to plain strings in mdkg.
    let (code, show) = json(&dir, &["skills", "show", "mdkg-workflow", "--json"]);
    assert_eq!(code, 0, "{show}");
    let tags: Vec<&str> = show["data"]["skill"]["tags"]
        .as_array()
        .expect("tags")
        .iter()
        .filter_map(|t| t.as_str())
        .collect();
    assert_eq!(tags, ["stage:plan", "stage:execute", "mdkg"]);
    let desc = show["data"]["skill"]["description"]
        .as_str()
        .expect("description");
    assert!(!desc.starts_with('"') && !desc.ends_with('"'), "{desc}");
    assert!(desc.contains("whatever the agent: mdkg"), "{desc}");
    let (code, listed) = json(&dir, &["skills", "list", "--tags", "stage:plan", "--json"]);
    assert_eq!(code, 0, "{listed}");
    // Every shipped skill is tagged stage:plan.
    assert_eq!(listed["data"]["count"], SHIPPED_SKILLS.len(), "{listed}");

    // Canonical and both mirrored SKILL.md copies carry quoted description and quoted tags.
    for rel in [
        ".mdkg/skills/mdkg-workflow/SKILL.md",
        ".agents/skills/mdkg-workflow/SKILL.md",
        ".claude/skills/mdkg-workflow/SKILL.md",
    ] {
        let text = std::fs::read_to_string(dir.join(rel)).expect(rel);
        assert!(
            text.contains("description: \"Use for every task"),
            "{rel} description must be quoted"
        );
        assert!(
            text.contains("tags: [\"stage:plan\", \"stage:execute\", \"mdkg\"]"),
            "{rel} tags must be quoted"
        );
    }

    // Negative: unquoted `: ` in description fails validation (exit 2).
    skill(
        &dir,
        "bad-colon",
        "name: bad-colon\ndescription: Unquoted colon: breaks YAML parsers",
    );
    let (code, v) = json(&dir, &["skills", "validate", "bad-colon", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert!(codes(&v).contains(&"skill.invalid".to_string()), "{v}");

    // Negative: unquoted `: ` inside a flow list fails validation (exit 2).
    skill(
        &dir,
        "bad-list-map",
        "name: bad-list-map\ndescription: Fine\ntags: [stage: plan]",
    );
    let (code, v) = json(&dir, &["skills", "validate", "bad-list-map", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert!(codes(&v).contains(&"skill.invalid".to_string()), "{v}");

    // Negative: lone quote fails validation (exit 2).
    skill(&dir, "bad-quote", "name: bad-quote\ndescription: \"");
    let (code, v) = json(&dir, &["skills", "validate", "bad-quote", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert!(codes(&v).contains(&"skill.invalid".to_string()), "{v}");

    // Negative: missing space after `:` fails validation (exit 2).
    skill(&dir, "bad-space", "name:bad-space\ndescription: Fine");
    let (code, v) = json(&dir, &["skills", "validate", "bad-space", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert!(codes(&v).contains(&"skill.invalid".to_string()), "{v}");

    // Warning: unquoted `:` in flow-list item (older/strict YAML parsers such as macOS Psych).
    skill(
        &dir,
        "psych-tag",
        "name: psych-tag\ndescription: Fine\ntags: [stage:plan]",
    );
    let (code, v) = json(&dir, &["skills", "validate", "psych-tag", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert!(
        v["data"]["warnings"].as_u64().unwrap_or(0) >= 1,
        "unquoted colon in flow list must warn: {v}"
    );
    assert!(codes(&v).contains(&"skill.invalid".to_string()), "{v}");
    assert!(
        v.to_string().contains("macOS Ruby Psych"),
        "warning should name older/strict YAML parsers such as macOS Ruby Psych: {v}"
    );

    // Negative (M2): leading indentation on a top-level mapping key fails validation (exit 2).
    skill(
        &dir,
        "bad-indent",
        "name: bad-indent\n description: Indented top-level key",
    );
    let (code, v) = json(&dir, &["skills", "validate", "bad-indent", "--json"]);
    assert_eq!(code, 2, "{v}");
    assert!(codes(&v).contains(&"skill.invalid".to_string()), "{v}");

    // Negative (M5 + m2): unquoted non-string YAML scalars (null, ~, bool, int, float)
    // are rejected for string fields (name, description, version) with a clear YAML
    // type message, while quoted string equivalents pass.
    for (slug, fm, expect_type) in [
        ("num-name", "name: 42\ndescription: Fine", "YAML number"),
        (
            "null-desc",
            "name: null-desc\ndescription: null",
            "YAML null",
        ),
        (
            "tilde-desc",
            "name: tilde-desc\ndescription: ~",
            "YAML null",
        ),
        (
            "bool-desc",
            "name: bool-desc\ndescription: true",
            "YAML boolean",
        ),
        (
            "float-ver",
            "name: float-ver\ndescription: Fine\nversion: 3.14",
            "YAML number",
        ),
    ] {
        skill(&dir, slug, fm);
        let (code, v) = json(&dir, &["skills", "validate", slug, "--json"]);
        assert_eq!(code, 2, "{slug} must fail validation: {v}");
        assert!(codes(&v).contains(&"skill.invalid".to_string()), "{v}");
        let text = v.to_string();
        assert!(
            text.contains(expect_type) && text.contains("wrap it in quotes"),
            "{slug} should explain {expect_type}: {v}"
        );
    }
    skill(
        &dir,
        "quoted-scalars",
        "name: \"42\"\ndescription: \"null\"\nversion: \"3.14\"",
    );
    let (code, v) = json(&dir, &["skills", "validate", "quoted-scalars", "--json"]);
    assert_eq!(code, 0, "quoted scalars must pass validation: {v}");
    assert_eq!(v["data"]["errors"], 0, "{v}");

    // Positive (M1 & M3): valid YAML constructs (quoted commas in flow lists,
    // folded block scalar description, extension flow map, and quoted commas/
    // escapes in scripts) validate cleanly and mirror with preserved exec bits.
    let valid_dir = temp("skills-yaml-rich", true);
    let (code, v) = json(&valid_dir, &["init", "--graph-only", "--json"]);
    assert_eq!(code, 0, "{v}");
    declare(&valid_dir, MIRRORS);
    skill(
        &valid_dir,
        "rich-yaml",
        concat!(
            "name: rich-yaml\n",
            "description: >-\n",
            "  First folded line\n",
            "  second folded line\n",
            "tags: [\"one,,two\", \"stage:plan\"]\n",
            "scripts: [\"scripts/tool,one.sh\", \"scripts/it\\\"s.sh\"]\n",
            "x-example.options: {limit: 3}",
        ),
    );
    let scripts_dir = valid_dir.join(".mdkg/skills/rich-yaml/scripts");
    std::fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
    for script_name in ["tool,one.sh", "it\"s.sh"] {
        let p = scripts_dir.join(script_name);
        std::fs::write(&p, "#!/bin/sh\necho ok\n").expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
    }
    let (code, v) = json(&valid_dir, &["skills", "sync", "--json"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = json(&valid_dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["data"]["errors"], 0, "{v}");
    assert_eq!(v["data"]["warnings"], 0, "{v}");
    let (code, show) = json(&valid_dir, &["skills", "show", "rich-yaml", "--json"]);
    assert_eq!(code, 0, "{show}");
    assert_eq!(
        show["data"]["skill"]["description"],
        "First folded line second folded line"
    );
    assert_eq!(
        show["data"]["skill"]["tags"],
        serde_json::json!(["one,,two", "stage:plan"])
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for mirror in [".agents/skills", ".claude/skills"] {
            for script_name in ["tool,one.sh", "it\"s.sh"] {
                let mirrored = valid_dir
                    .join(mirror)
                    .join("rich-yaml/scripts")
                    .join(script_name);
                let mode = std::fs::metadata(&mirrored)
                    .expect("mirrored script")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(
                    mode & 0o111,
                    0o111,
                    "{mirror} {script_name} must keep exec bit (mode {mode:o})"
                );
            }
        }
    }

    // Upgrade compatibility: an existing 0.7.4-0.7.7/pre-fix 0.7.8
    // graph carrying the legacy unquoted-colon `mdkg-workflow/SKILL.md` still
    // works with `skills show` and `skills list`, fails `skills validate` (exit 2)
    // and `doctor --strict` (even at version 0.7.8), and heals cleanly via
    // `skills add mdkg-workflow --replace`.
    let legacy_dir = temp("skills-legacy-workflow", true);
    let (code, v) = json(&legacy_dir, &["init", "--json"]);
    assert_eq!(code, 0, "{v}");
    let legacy_skill = concat!(
        "---\n",
        "name: mdkg-workflow\n",
        "description: Use for every task in a project that uses mdkg (a `.mdkg/` folder, or `mdkg.graph.ref` set), whatever the agent: mdkg is the system of record.\n",
        "tags: [stage:plan, stage:execute, mdkg]\n",
        "version: 0.7.8\n",
        "authors: [mdkg]\n",
        "---\n\n",
        "# mdkg workflow\n",
    );
    std::fs::write(
        legacy_dir.join(".mdkg/skills/mdkg-workflow/SKILL.md"),
        legacy_skill,
    )
    .expect("write legacy skill");
    // Those releases seeded no capability advisor skill.
    std::fs::remove_dir_all(legacy_dir.join(".mdkg/skills/mdkg-capability-advisor"))
        .expect("drop the advisor an older init never seeded");

    // (a) `skills show` and `skills list` remain backwards-compatible.
    let (code, show) = json(&legacy_dir, &["skills", "show", "mdkg-workflow", "--json"]);
    assert_eq!(code, 0, "legacy workflow skill must still show: {show}");
    assert_eq!(show["data"]["skill"]["name"], "mdkg-workflow", "{show}");
    let (code, list) = json(&legacy_dir, &["skills", "list", "--json"]);
    assert_eq!(code, 0, "legacy workflow skill must still list: {list}");
    assert_eq!(list["data"]["count"], 1, "{list}");

    // (b) `skills validate` still enforces strict YAML (exit 2) with refresh hint.
    let (code, val) = json(&legacy_dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 2, "legacy workflow skill must fail validate: {val}");
    assert!(
        val.to_string()
            .contains("skills add mdkg-workflow --replace"),
        "validate hint should point to refresh command: {val}"
    );

    // (c) `doctor` flags the legacy unquoted-colon header even when version matches.
    let (code, doc) = json(&legacy_dir, &["doctor", "--json"]);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(
        status_of(&doc, "agents"),
        "warning",
        "doctor must warn on legacy non-YAML mdkg-workflow even at matching version: {doc}"
    );
    let (code, _) = json(&legacy_dir, &["doctor", "--strict", "--json"]);
    assert_eq!(code, 2, "doctor --strict must fail on legacy mdkg-workflow");

    // (d) `skills add mdkg-workflow --replace` heals both validate and doctor.
    let (code, rep) = json(
        &legacy_dir,
        &["skills", "add", "mdkg-workflow", "--replace", "--json"],
    );
    assert_eq!(code, 0, "{rep}");
    let (code, val) = json(&legacy_dir, &["skills", "validate", "--json"]);
    assert_eq!(code, 0, "{val}");
    assert_eq!(val["data"]["errors"], 0, "{val}");
    assert_eq!(val["data"]["warnings"], 0, "{val}");
    let (code, doc) = json(&legacy_dir, &["doctor", "--json"]);
    assert_eq!(code, 0, "{doc}");
    assert_eq!(status_of(&doc, "agents"), "ok", "{doc}");
}
