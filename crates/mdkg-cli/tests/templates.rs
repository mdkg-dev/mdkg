//! This repository's own node templates (`.mdkg/templates`) make valid
//! nodes through `mdkg new`, in a throwaway repository.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

mod common;

struct Scratch(common::temp::Root);

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::env::var_os("MDKG_KEEP_SCRATCH").is_none() {
            self.0.cleanup();
        }
    }
}

fn scratch() -> Scratch {
    let dir = common::temp::dir("mdkg-cli-templates");
    Scratch(dir.canonical())
}

fn isolated(cmd: &mut Command) -> &mut Command {
    common::without_launcher_env(cmd);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = isolated(
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "core.hooksPath=/dev/null", "-c", "init.templateDir="])
            .args(args),
    )
    .output()
    .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(dir: &Path, path: &str, text: &str) {
    let file = dir.join(path);
    fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    fs::write(file, text).expect("write");
}

/// A repository with a config and one commit; returns it and that commit.
fn repo() -> (Scratch, String) {
    let s = scratch();
    common::test_git::init(&s.0, "main");
    write(
        &s.0,
        ".mdkg/config.json",
        "{\"tool\": \"mdkg\", \"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"01900000-0000-7000-8000-000000000001\"}\n",
    );
    write(
        &s.0,
        ".mdkg/work/task-fixture.md",
        &format!(
            "---\nid: task-01900000-0000-7000-8000-000000000002\ntype: task\ntitle: Fixture task\nstatus: todo\npriority: 2\ncreated: 2024-06-09T00:00:00.000Z\nupdated: 2024-06-09T00:00:00.000Z\n---\nFixture body.\n{}",
            common::ACTIVE_TASK_BODY
        ),
    );
    write(&s.0, "README.md", "hello\n");
    git(&s.0, &["add", "-A"]);
    git(&s.0, &["commit", "-q", "-m", "base"]);
    let base = git(&s.0, &["rev-parse", "HEAD"]);
    (s, base)
}

fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn repository_local_templates_create_valid_nodes() {
    use std::os::unix::fs::PermissionsExt;
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let settings: Value = match fs::read(source.join(".mdkg/config.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).expect("repository config"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => panic!("repository config: {error}"),
    };
    let root_path = settings["templates"]["root_path"]
        .as_str()
        .unwrap_or(".mdkg/templates");
    let set = settings["templates"]["default_set"]
        .as_str()
        .unwrap_or("default");
    let relative = Path::new(root_path).join(set);
    assert!(
        !relative.as_os_str().is_empty()
            && relative.components().all(|part| matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )),
        "template fixture requires a relative repository template set"
    );
    let templates = source.join(&relative);
    if fs::symlink_metadata(&templates)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        std::io::Write::write_all(
            &mut std::io::stderr(),
            b"skipped: repository_local_templates_create_valid_nodes: active local template set absent\n",
        ).expect("skip reason");
        return;
    }
    assert!(
        templates
            .canonicalize()
            .expect("active templates")
            .starts_with(&source),
        "template fixture must stay inside the repository"
    );
    fn copy_templates(from: &Path, to: &Path) {
        let kind = fs::symlink_metadata(from)
            .expect("template metadata")
            .file_type();
        assert!(
            !kind.is_symlink(),
            "local template link: {}",
            from.display()
        );
        if kind.is_dir() {
            fs::create_dir_all(to).expect("template directory");
            for entry in fs::read_dir(from).expect("templates") {
                let entry = entry.expect("template entry");
                copy_templates(&entry.path(), &to.join(entry.file_name()));
            }
        } else {
            assert!(kind.is_file(), "special local template: {}", from.display());
            let mut bytes = fs::read(from).expect("template");
            bytes.extend_from_slice(b"\nLOCAL_TEMPLATE_FIXTURE_OVERRIDE\n");
            fs::write(to, bytes).expect("fixture template");
        }
    }
    let (s, _) = repo();
    let home = scratch();
    // Protect private content even after a crash or MDKG_KEEP_SCRATCH.
    for dir in [&s.0, &home.0] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("private fixture root");
    }
    let fixture_templates = s.0.join(".mdkg/templates").join(set);
    copy_templates(&templates, &fixture_templates);
    write(
        &s.0,
        ".mdkg/config.json",
        &serde_json::json!({
            "schema_version": 3, "format_version": "0.7",
            "graph_id": "01900000-0000-7000-8000-000000000001",
            "work": {"location": "git"},
            "templates": {"root_path": ".mdkg/templates", "default_set": set}
        })
        .to_string(),
    );
    // The loop template names an optional skill; supply only that fixture
    // dependency, without loading any user or repository skill instructions.
    write(
        &s.0,
        ".mdkg/skills/pursue-mdkg-loop/SKILL.md",
        "# Fixture skill\nOnly a reference target for template validation.\n",
    );
    commit(&s.0, "actual local templates");
    let run = |args: &[&str]| {
        isolated(Command::new(env!("CARGO_BIN_EXE_mdkg")).current_dir(&s.0))
            .env("HOME", &home.0)
            .env("XDG_CONFIG_HOME", home.0.join("config"))
            .env("XDG_DATA_HOME", home.0.join("data"))
            .env("CODEX_HOME", home.0.join("codex"))
            .args(["--as", "template-check"])
            .args(args)
            .arg("--json")
            .output()
            .expect("fixture CLI")
    };
    for kind in [
        "task",
        "bug",
        "feat",
        "spike",
        "test",
        "epic",
        "goal",
        "loop",
        "checkpoint",
        "edd",
        "dec",
        "prd",
        "prop",
        "rule",
    ] {
        let output = run(&["new", kind, &format!("Local {kind} template")]);
        assert!(
            output.status.success(),
            "{kind}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let report: Value = serde_json::from_slice(&output.stdout).expect("new report");
        let file = if kind == "checkpoint" { "chk" } else { kind };
        if !templates.join(format!("{file}.md")).is_file() {
            continue; // A partial override legitimately uses bundled defaults.
        }
        assert!(
            report["data"]["node"]["body"]
                .as_str()
                .is_some_and(|body| body.contains("LOCAL_TEMPLATE_FIXTURE_OVERRIDE")),
            "bundled template substituted for {kind}: {report}"
        );
    }
    let output = run(&["validate"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    if templates.join("task.md").is_file() {
        let blocker = run(&["new", "task", "Unfinished blocker"]);
        assert!(
            blocker.status.success(),
            "{}",
            String::from_utf8_lossy(&blocker.stdout)
        );
        let blocker: Value = serde_json::from_slice(&blocker.stdout).unwrap();
        let id = blocker["data"]["node"]["id"].as_str().expect("blocker id");
        let dependent = run(&["new", "task", "Blocked task", "--blocked-by", id]);
        assert!(
            dependent.status.success(),
            "{}",
            String::from_utf8_lossy(&dependent.stdout)
        );
        let dependent: Value = serde_json::from_slice(&dependent.stdout).unwrap();
        assert!(
            dependent["data"]["node"]["edges"]["blocked_by"]
                .as_array()
                .is_some_and(|values| values.iter().any(|v| v == id)),
            "active template silently dropped blocked_by: {dependent}"
        );

        // Negative control: the positive assertion must detect an omitted
        // optional field, even though such a node can still validate.
        let task = fixture_templates.join("task.md");
        let original = fs::read_to_string(&task).expect("task override");
        let missing_field = original
            .lines()
            .filter(|line| !line.starts_with("blocked_by:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_ne!(original, missing_field, "missing blocked_by control");
        fs::write(&task, missing_field).unwrap();
        let negative = run(&["new", "task", "Missing optional field", "--blocked-by", id]);
        let negative: Value = serde_json::from_slice(&negative.stdout).unwrap();
        assert!(
            !negative["data"]["node"]["edges"]["blocked_by"]
                .as_array()
                .is_some_and(|values| values.iter().any(|v| v == id)),
            "negative control preserved the deliberately removed field: {negative}"
        );

        fs::write(&task, "---\ntype: [broken\n---\n").unwrap();
        let malformed = run(&["new", "task", "Invalid template"]);
        assert!(!malformed.status.success());
        let malformed: Value = serde_json::from_slice(&malformed.stdout).unwrap();
        assert_eq!(
            malformed["diagnostics"][0]["code"], "frontmatter.bad_list",
            "{malformed}"
        );
        assert_eq!(
            malformed["diagnostics"][0]["path"], "<template>",
            "{malformed}"
        );
    }
}
