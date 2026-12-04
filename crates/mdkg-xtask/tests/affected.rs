//! The planner `check --affected` calls in process
//! ([`mdkg_xtask::affected::select`], over `mdkg_affected`) end to end, on
//! throwaway git repositories: the checks that fail closed to a full run,
//! the per-path report, and this repository's own rules. Each selection
//! runs in a child of this test program ([`affected_env`]), with the
//! caller's Git and launcher variables cleared, so the case about a
//! caller's environment can set its own.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use mdkg_api::host;
use serde_json::Value;

// The launcher's variables, from the kernel's one definition, so a
// renamed variable is still cleared.
const LAUNCHER_ENV: &[&str] = &[
    host::TURN_MARK,
    "MDKG_BIN",
    host::ACTOR_ENV,
    host::MAIN_REF_ENV,
    host::TRUSTED_COMMON_DIR_ENV,
    host::TRUSTED_WORKTREE_ENV,
    host::SESSION_ENV,
    "TRACEPARENT",
    host::REFUSE_UPGRADE_ENV,
];

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::env::var_os("MDKG_KEEP_SCRATCH").is_none() {
            fs::remove_dir_all(&self.0).ok();
        }
    }
}

fn scratch() -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mdkg-xtask-affected-{}-{n}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => break path,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("reserve test directory: {e}"),
        }
    };
    Scratch(fs::canonicalize(dir).expect("canonical"))
}

fn isolated(cmd: &mut Command) -> &mut Command {
    for key in LAUNCHER_ENV {
        cmd.env_remove(key);
    }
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

#[test]
fn fixture_git_ignores_inherited_repository_and_index_overrides() {
    const CHILD: &str = "MDKG_AFFECTED_FIXTURE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let (s, _) = repo();
        write(&s.0, "change.txt", "fixture\n");
        commit(&s.0, "fixture change");
        return;
    }
    let s = scratch();
    let index = s.0.join("external-index");
    fs::write(&index, b"untouched").unwrap();
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fixture_git_ignores_inherited_repository_and_index_overrides",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("GIT_DIR", s.0.join("other-git"))
        .env("GIT_WORK_TREE", s.0.join("other-worktree"))
        .env("GIT_INDEX_FILE", &index)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fs::read(index).unwrap(), b"untouched");
}

fn write(dir: &Path, path: &str, text: &str) {
    let file = dir.join(path);
    fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    fs::write(file, text).expect("write");
}

/// A repository with a config and one commit; returns it and that commit.
fn repo() -> (Scratch, String) {
    let s = scratch();
    test_git::init(&s.0, "main");
    write(
        &s.0,
        ".mdkg/config.json",
        "{\"tool\": \"mdkg\", \"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"01900000-0000-7000-8000-000000000001\"}\n",
    );
    write(
        &s.0,
        ".mdkg/work/task-fixture.md",
        "---\nid: task-01900000-0000-7000-8000-000000000002\ntype: task\ntitle: Fixture task\nstatus: todo\npriority: 2\ncreated: 2024-06-09T00:00:00.000Z\nupdated: 2024-06-09T00:00:00.000Z\n---\nFixture body.\n",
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

/// The request [`affected_env`] hands its child: the folder and the flags.
const CHILD: &str = "MDKG_XTASK_AFFECTED_CHILD";
/// What the child's answer follows on its line (after libtest's own
/// `test planner_child ... `): `<exit code> <envelope JSON>`.
const ANSWER: &str = "affected-child: ";

/// The selection at `dir` for these flags (`--base`, `--head`, `--main`,
/// `--targets`): its exit code (0, or the error's) and its envelope
/// (`ok` with `data`, or `ok: false` with `diagnostics`).
fn affected(dir: &Path, args: &[&str]) -> (i32, Value) {
    affected_env(dir, args, &[], &[])
}

/// [`affected`] in a child of this test program, its Git and launcher
/// variables cleared ([`isolated`]), then `set` added and `unset` removed.
fn affected_env(dir: &Path, args: &[&str], set: &[(&str, &OsStr)], unset: &[&str]) -> (i32, Value) {
    let request = serde_json::json!({"dir": dir, "args": args});
    let mut cmd = Command::new(std::env::current_exe().expect("this test program"));
    isolated(cmd.current_dir(dir))
        .args(["--ignored", "--exact", "planner_child", "--nocapture"])
        .args(["--test-threads", "1"])
        .env(CHILD, request.to_string());
    for (name, value) in set {
        cmd.env(name, value);
    }
    for name in unset {
        cmd.env_remove(name);
    }
    let out = cmd.output().expect("run the planner's child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let answer = stdout
        .lines()
        .find_map(|line| line.split_once(ANSWER).map(|(_, answer)| answer))
        .unwrap_or_else(|| {
            panic!(
                "the child gave no answer:\n{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    let (code, envelope) = answer.split_once(' ').expect("code and envelope");
    (
        code.parse().expect("exit code"),
        serde_json::from_str(envelope).expect("envelope"),
    )
}

/// The planner's answer as an envelope, and its exit code.
fn envelope(answer: Result<mdkg_affected::AffectedData, mdkg_api::GraphError>) -> (i32, Value) {
    match answer {
        Ok(data) => (0, serde_json::json!({"ok": true, "data": data})),
        Err(error) => (
            i32::from(error.exit_code()),
            serde_json::json!({
                "ok": false,
                "diagnostics": [mdkg_api::envelope::DiagnosticOut::from(&*error.diagnostic)],
            }),
        ),
    }
}

/// [`affected_env`]'s child: selects in process for the request in
/// [`CHILD`] and prints the answer. It checks nothing itself.
#[test]
#[ignore = "affected_env's child; not a check of its own"]
fn planner_child() {
    let request = std::env::var_os(CHILD)
        .expect("run only as affected_env's child, which sets MDKG_XTASK_AFFECTED_CHILD");
    let request: Value = serde_json::from_str(&request.to_string_lossy()).expect("request");
    let dir = PathBuf::from(request["dir"].as_str().expect("dir"));
    let args: Vec<String> = request["args"]
        .as_array()
        .expect("args")
        .iter()
        .map(|a| a.as_str().expect("arg").to_owned())
        .collect();
    let (mut base, mut head, mut main, mut targets) = (None, "HEAD".to_owned(), None, false);
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (word.as_str(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| words.next().cloned())
                .expect("a value")
        };
        match flag {
            "--base" => base = Some(value()),
            "--head" => head = value(),
            "--main" => main = Some(value()),
            "--targets" => targets = true,
            other => panic!("not a selection flag: {other}"),
        }
    }
    let root = fs::canonicalize(&dir).unwrap_or(dir);
    let answer = mdkg_xtask::affected::select(
        &root,
        &base.expect("--base"),
        &head,
        main.as_deref(),
        targets,
        // The PATH this child was given, as the withdrawn command's was.
        &std::env::var_os("PATH").unwrap_or_default(),
    );
    let (code, envelope) = envelope(answer);
    println!("{ANSWER}{code} {envelope}");
}

fn affected_targets(dir: &Path, args: &[&str]) -> (i32, Value) {
    let mut args = args.to_vec();
    args.push("--targets");
    affected(dir, &args)
}

fn codes(v: &Value) -> Vec<String> {
    v["data"]["reasons"]
        .as_array()
        .expect("reasons")
        .iter()
        .map(|r| r["code"].as_str().expect("code").to_string())
        .collect()
}

#[test]
fn no_change_is_selective_with_nothing_to_run() {
    let (s, base) = repo();
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0);
    assert_eq!(v["data"]["mode"], "selective");
    assert!(codes(&v).is_empty());
    assert_eq!(v["data"]["paths"], serde_json::json!([]));
    assert_eq!(v["data"]["base"]["sha"], base.as_str());
    assert_eq!(v["data"]["head"]["sha"], base.as_str());
}

#[test]
fn a_path_nothing_maps_forces_a_full_run() {
    let (s, base) = repo();
    write(&s.0, "z.txt", "z\n");
    write(&s.0, "a b.txt", "a\n");
    commit(&s.0, "two files");
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "a full run is a decision, not a failure");
    assert_eq!(v["data"]["mode"], "full");
    let paths: Vec<&str> = v["data"]["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .map(|p| p["path"].as_str().expect("path"))
        .collect();
    assert_eq!(paths, ["a b.txt", "z.txt"], "sorted, spaces kept");
    assert_eq!(codes(&v), ["unmatched_path", "unmatched_path"]);
    assert_eq!(v["data"]["selected"]["go"], serde_json::json!([]));
}

#[test]
fn a_rename_reports_both_paths() {
    let (s, base) = repo();
    fs::create_dir_all(s.0.join("docs")).expect("mkdir");
    git(&s.0, &["mv", "README.md", "docs/README.md"]);
    commit(&s.0, "move");
    let (_, v) = affected(&s.0, &["--base", &base]);
    let p = &v["data"]["paths"][0];
    assert_eq!(p["status"], "R");
    assert_eq!(p["path"], "docs/README.md");
    assert_eq!(p["old_path"], "README.md");
}

#[test]
fn a_missing_base_is_full() {
    let (s, _) = repo();
    let (exit, v) = affected(
        &s.0,
        &["--base", "0123456789012345678901234567890123456789"],
    );
    assert_eq!(exit, 0);
    assert_eq!(v["data"]["mode"], "full");
    assert_eq!(codes(&v), ["base_missing"]);
    assert!(v["data"]["base"].get("sha").is_none());
}

#[test]
fn a_revision_that_looks_like_an_option_is_only_a_revision() {
    let (s, _) = repo();
    let (_, v) = affected(&s.0, &["--base=--output=leaked.txt"]);
    assert_eq!(codes(&v), ["base_missing"]);
    assert!(!s.0.join("leaked.txt").exists());
}

#[test]
fn a_base_that_isnt_an_ancestor_is_full() {
    let (s, base) = repo();
    git(&s.0, &["checkout", "-q", "-b", "side"]);
    write(&s.0, "side.txt", "s\n");
    let side = commit(&s.0, "side");
    git(&s.0, &["checkout", "-q", "main"]);
    write(&s.0, "main.txt", "m\n");
    commit(&s.0, "main");
    let (_, v) = affected(&s.0, &["--base", &side]);
    assert!(codes(&v).contains(&"base_not_ancestor".to_string()), "{v}");
    assert_eq!(v["data"]["mode"], "full");
    let _ = base;
}

#[test]
fn the_same_inputs_give_the_same_bytes() {
    let (s, base) = repo();
    for f in ["c.txt", "a.txt", "b/x.txt"] {
        write(&s.0, f, "x\n");
    }
    commit(&s.0, "three");
    let run = || affected(&s.0, &["--base", &base]).1.to_string();
    assert_eq!(run(), run());
}

#[test]
fn a_deletion_is_reported() {
    let (s, base) = repo();
    git(&s.0, &["rm", "-q", "README.md"]);
    commit(&s.0, "delete");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["paths"][0]["status"], "D");
    assert_eq!(v["data"]["paths"][0]["path"], "README.md");
    assert_eq!(v["data"]["mode"], "full", "nothing maps README.md");
}

#[test]
fn a_missing_head_is_full() {
    let (s, base) = repo();
    let (exit, v) = affected(&s.0, &["--base", &base, "--head", "no-such-branch"]);
    assert_eq!(exit, 0);
    assert_eq!(codes(&v), ["head_missing"]);
    assert!(v["data"]["head"].get("sha").is_none());
}

#[test]
fn a_shallow_clone_without_the_history_says_to_fetch_more() {
    let (s, base) = repo();
    for i in 0..3 {
        write(&s.0, &format!("f{i}.txt"), "x\n");
        commit(&s.0, &format!("c{i}"));
    }
    let clone = scratch();
    let url = format!("file://{}", s.0.display());
    git(&clone.0, &["clone", "-q", "--depth", "1", &url, "c"]);
    let c = clone.0.join("c");
    test_git::set_identity(&c);
    git(&c, &["fetch", "-q", "--depth", "1", "origin", &base]);
    let (_, v) = affected(&c, &["--base", &base]);
    assert_eq!(codes(&v)[0], "base_not_ancestor", "{v}");
    assert_eq!(v["data"]["mode"], "full");
    let detail = v["data"]["reasons"][0]["detail"]
        .as_str()
        .unwrap_or_default();
    assert!(detail.contains("shallow clone"), "{detail}");
}

#[test]
fn a_path_that_isnt_utf8_is_full() {
    use std::os::unix::ffi::OsStrExt;
    let (s, base) = repo();
    let blob = git(&s.0, &["hash-object", "-w", "README.md"]);
    let mut info = format!("100644,{blob},").into_bytes();
    info.extend_from_slice(b"bad\xff.txt");
    let out = isolated(
        Command::new("git")
            .arg("-C")
            .arg(&s.0)
            .args(["update-index", "--add", "--cacheinfo"])
            .arg(std::ffi::OsStr::from_bytes(&info)),
    )
    .output()
    .expect("git");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(&s.0, &["commit", "-q", "-m", "non-utf8"]);
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert!(codes(&v).contains(&"unreadable_path".to_string()), "{v}");
    assert_eq!(v["data"]["mode"], "full");
}

#[test]
fn outside_a_repository_is_an_error() {
    let s = scratch();
    write(
        &s.0,
        ".mdkg/config.json",
        "{\"tool\": \"mdkg\", \"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"01900000-0000-7000-8000-000000000001\"}\n",
    );
    let (code, v) = affected_env(
        &s.0,
        &["--base", "HEAD"],
        &[(
            "GIT_CEILING_DIRECTORIES",
            s.0.parent().expect("parent").as_os_str(),
        )],
        &[],
    );
    assert_eq!(code, 4);
    assert_eq!(v["ok"], false);
    assert_eq!(v["diagnostics"][0]["code"], "io.git_failed");
}

#[test]
fn replace_refs_dont_hide_a_change() {
    let (s, base) = repo();
    write(&s.0, "main.go", "package main\n");
    let head = commit(&s.0, "add main.go");
    // A replacement for head with base's tree: with replace refs honoured,
    // head looks like it changes nothing.
    let tree = git(&s.0, &["rev-parse", &format!("{base}^{{tree}}")]);
    let fake = git(&s.0, &["commit-tree", &tree, "-p", &base, "-m", "fake"]);
    git(&s.0, &["replace", &head, &fake]);
    git(&s.0, &["reset", "-q", "--hard"]);
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    let paths: Vec<&str> = v["data"]["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .map(|p| p["path"].as_str().expect("path"))
        .collect();
    assert_eq!(paths, ["main.go"], "the real head's change is seen");
}

#[test]
fn grafts_and_repository_replace_settings_dont_hide_a_change() {
    for how in ["graft file", "graft env", "useReplaceRefs"] {
        let (s, base) = repo();
        write(&s.0, "main.go", "package main\n");
        let head = commit(&s.0, "add main.go");
        // A commit with head's tree: grafted in as head's parent, or as the
        // parent of head's replacement, it makes `HEAD~1` name a commit
        // with no change.
        let tree = git(&s.0, &["rev-parse", "HEAD^{tree}"]);
        let fake = git(&s.0, &["commit-tree", &tree, "-p", &base, "-m", "fake"]);
        let graft = format!("{head} {fake}\n");
        let file = s.0.join("grafts");
        let mut set: Vec<(&str, &OsStr)> = Vec::new();
        match how {
            "graft file" => {
                fs::create_dir_all(s.0.join(".git/info")).expect("git info");
                fs::write(s.0.join(".git/info/grafts"), &graft).expect("graft");
            }
            "graft env" => {
                fs::write(&file, &graft).expect("graft");
                set.push(("GIT_GRAFT_FILE", file.as_os_str()));
            }
            _ => {
                let same = git(&s.0, &["commit-tree", &tree, "-p", &fake, "-m", "same"]);
                git(&s.0, &["replace", &head, &same]);
                git(&s.0, &["config", "core.useReplaceRefs", "true"]);
            }
        }
        let (_, v) = affected_env(&s.0, &["--base", "HEAD~1"], &set, &[]);
        assert_eq!(v["data"]["base"]["sha"], base.as_str(), "{how}: {v}");
        let paths: Vec<&str> = v["data"]["paths"]
            .as_array()
            .expect("paths")
            .iter()
            .map(|p| p["path"].as_str().expect("path"))
            .collect();
        assert_eq!(paths, ["main.go"], "{how}");
    }
}

/// The decision's data, for comparing two runs.
fn decision(dir: &Path, base: &str) -> Value {
    let (exit, v) = affected(dir, &["--base", base]);
    assert_eq!(exit, 0, "{v}");
    v["data"].clone()
}

#[test]
fn the_checkout_doesnt_change_the_answer() {
    type Setup = fn(&Path);
    let setups: [(&str, Setup); 6] = [
        ("tracked edit", |d| write(d, "README.md", "edited\n")),
        ("untracked file", |d| write(d, "new.go", "package main\n")),
        ("staged edit", |d| {
            write(d, "README.md", "staged\n");
            git(d, &["add", "README.md"]);
        }),
        ("skip-worktree", |d| {
            git(d, &["update-index", "--skip-worktree", "README.md"]);
            write(d, "README.md", "hidden\n");
        }),
        ("sparse checkout", |d| {
            git(d, &["sparse-checkout", "set", "a", ".mdkg"]);
        }),
        ("an unrelated branch, and a dirty edit", |d| {
            git(d, &["checkout", "-q", "-b", "other"]);
            write(d, "other.txt", "o\n");
            git(d, &["add", "-A"]);
            git(d, &["commit", "-q", "-m", "other"]);
            git(d, &["checkout", "-q", "main"]);
            write(d, "README.md", "dirty on main\n");
        }),
    ];
    for (case, setup) in setups {
        let (s, base) = repo();
        write(&s.0, "a/x.txt", "x\n");
        write(&s.0, "b/y.txt", "y\n");
        commit(&s.0, "two folders");
        let clean = decision(&s.0, &base);
        setup(&s.0);
        assert_eq!(decision(&s.0, &base), clean, "{case}");
    }
}

#[test]
fn head_can_be_any_commit() {
    let (s, base) = repo();
    write(&s.0, "one.txt", "1\n");
    let one = commit(&s.0, "one");
    write(&s.0, "two.txt", "2\n");
    commit(&s.0, "two");
    let (_, v) = affected(&s.0, &["--base", &base, "--head", &one]);
    assert_eq!(v["data"]["head"]["sha"], one.as_str());
    let paths: Vec<&str> = v["data"]["paths"]
        .as_array()
        .expect("paths")
        .iter()
        .map(|p| p["path"].as_str().expect("path"))
        .collect();
    assert_eq!(paths, ["one.txt"], "only what changed up to --head");
}

#[test]
fn no_filter_runs_even_for_racily_clean_entries() {
    let (s, _) = repo();
    let marker = s.0.join("filter-ran");
    let script = format!("sh -c 'echo ran >> {}; cat'", marker.display());
    // Attributes from every source git reads: the tree, info/attributes and
    // core.attributesFile.
    write(&s.0, ".gitattributes", "*.txt filter=probe diff=probe\n");
    write(&s.0, "f.txt", "a\n");
    commit(&s.0, "attributes");
    // An inexact rename: rename detection is where git reads blob content.
    let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
    write(&s.0, "g.txt", &long);
    commit(&s.0, "g");
    let base = git(&s.0, &["rev-parse", "HEAD"]);
    git(&s.0, &["mv", "g.txt", "h.txt"]);
    write(&s.0, "h.txt", &format!("{long}one more\n"));
    commit(&s.0, "rename g with an edit");
    write(&s.0, ".git/info/attributes", "* filter=probe\n");
    let extra = s.0.join("extra-attributes");
    fs::write(&extra, "* filter=probe\n").expect("write");
    git(
        &s.0,
        &[
            "config",
            "core.attributesFile",
            extra.to_str().expect("utf8"),
        ],
    );
    git(&s.0, &["config", "filter.probe.clean", &script]);
    git(&s.0, &["config", "filter.probe.smudge", &script]);
    git(&s.0, &["config", "filter.probe.process", "false"]);
    git(&s.0, &["config", "diff.probe.textconv", &script]);
    git(&s.0, &["config", "diff.probe.command", &script]);
    // Make the entries racily clean (the index no older than the files),
    // so git would compare their content through the filter.
    let out = isolated(
        Command::new("touch")
            .arg("-r")
            .arg(s.0.join("f.txt"))
            .arg(s.0.join(".git/index")),
    )
    .output()
    .expect("touch");
    assert!(out.status.success());
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["paths"][0]["status"], "R", "{v}");
    assert!(!marker.exists(), "a filter ran");
}

#[test]
fn a_partial_clone_is_full_without_reading_anything() {
    let (s, base) = repo();
    write(&s.0, "x.txt", "x\n");
    commit(&s.0, "x");
    git(&s.0, &["config", "uploadpack.allowFilter", "true"]);
    let clone = scratch();
    let url = format!("file://{}", s.0.display());
    git(&clone.0, &["clone", "-q", "--filter=blob:none", &url, "c"]);
    let c = clone.0.join("c");
    test_git::set_identity(&c);
    let (exit, v) = affected(&c, &["--base", &base]);
    assert_eq!(exit, 0);
    assert_eq!(codes(&v), ["partial_clone"], "{v}");
    // A GIT_CONFIG of the caller's can't hide the clone's own settings.
    let (_, hidden) = affected_env(
        &c,
        &["--base", &base],
        &[("GIT_CONFIG", OsStr::new("/dev/null"))],
        &[],
    );
    assert_eq!(codes(&hidden), ["partial_clone"], "{hidden}");
    assert_eq!(v["data"]["mode"], "full");
    assert!(
        v["data"]["base"].get("sha").is_none(),
        "nothing was resolved"
    );
    let (exit, strict) = affected_targets(&c, &["--base", &base]);
    assert_ne!(exit, 0, "{strict}");
    assert_eq!(strict["ok"], false);
    assert!(strict.get("data").is_none());
    assert_eq!(strict["diagnostics"][0]["code"], "io.git_failed");
    assert!(
        strict["diagnostics"][0]["hint"]
            .as_str()
            .expect("hint")
            .contains("without --filter")
    );
}

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn selected_go(v: &Value) -> Vec<String> {
    v["data"]["selected"]["go"]
        .as_array()
        .expect("go")
        .iter()
        .flat_map(|m| m["packages"].as_array().expect("packages").clone())
        .map(|p| p.as_str().expect("package").to_string())
        .collect()
}

/// A Go module: a <- b <- c by imports; d's tests import b; e stands alone.
/// The config (committed with the base) carries `rules`.
fn go_repo(rules: &str) -> (Scratch, String) {
    let s = scratch();
    test_git::init(&s.0, "main");
    write(
        &s.0,
        ".mdkg/config.json",
        &format!(
            "{{\"tool\": \"mdkg\", \"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"01900000-0000-7000-8000-000000000001\", \"affected\": {{\"rules\": [{rules}]}}}}\n"
        ),
    );
    write(&s.0, "go.mod", "module example.com/fx\n\ngo 1.21\n");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 1 }\n");
    write(&s.0, "a/schema.sql", "create table t (x int);\n");
    write(&s.0, "a/testdata/in.json", "{}\n");
    write(
        &s.0,
        "b/b.go",
        "package b\n\nimport \"example.com/fx/a\"\n\nfunc B() int { return a.A() }\n",
    );
    write(
        &s.0,
        "c/c.go",
        "package c\n\nimport \"example.com/fx/b\"\n\nfunc C() int { return b.B() }\n",
    );
    write(&s.0, "d/d.go", "package d\n\nfunc D() int { return 4 }\n");
    write(
        &s.0,
        "d/d_test.go",
        "package d\n\nimport (\n\t\"testing\"\n\n\t\"example.com/fx/b\"\n)\n\nfunc TestD(t *testing.T) { _ = b.B() }\n",
    );
    write(&s.0, "e/e.go", "package e\n\nfunc E() int { return 5 }\n");
    write(&s.0, "README.md", "fixture\n");
    git(&s.0, &["add", "-A"]);
    git(&s.0, &["commit", "-q", "-m", "base"]);
    let base = git(&s.0, &["rev-parse", "HEAD"]);
    (s, base)
}

fn fx(pkgs: &[&str]) -> Vec<String> {
    pkgs.iter().map(|p| format!("example.com/fx/{p}")).collect()
}

#[test]
fn go_a_package_selects_itself_its_importers_and_their_test_importers() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    for (path, text, want) in [
        (
            "a/a.go",
            "package a\n\nfunc A() int { return 2 }\n",
            vec!["a", "b", "c", "d"],
        ),
        (
            "d/d_test.go",
            "package d\n\nimport \"testing\"\n\nfunc TestD(t *testing.T) {}\n",
            vec!["d"],
        ),
        (
            "e/e.go",
            "package e\n\nfunc E() int { return 6 }\n",
            vec!["e"],
        ),
        (
            "a/testdata/in.json",
            "{\"x\": 1}\n",
            vec!["a", "b", "c", "d"],
        ),
        (
            "a/schema.sql",
            "create table t (y int);\n",
            vec!["a", "b", "c", "d"],
        ),
        ("f/f.go", "package f\n\nfunc F() {}\n", vec!["f"]),
    ] {
        let (s, base) = go_repo("");
        write(&s.0, path, text);
        commit(&s.0, path);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], "selective", "{path}: {v}");
        assert_eq!(selected_go(&v), fx(&want), "{path}");
        assert_eq!(v["data"]["selected"]["go"][0]["module"], "example.com/fx");
        assert_eq!(v["data"]["selected"]["go"][0]["dir"], ".");
        assert_eq!(
            v["data"]["paths"][0]["matched_by"],
            serde_json::json!(["go"]),
            "{path}"
        );
    }
}

#[test]
fn go_a_rename_selects_both_sides() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    git(&s.0, &["mv", "e/e.go", "d/e.go"]);
    write(&s.0, "d/e.go", "package d\n\nfunc E() int { return 5 }\n");
    write(&s.0, "e/keep.go", "package e\n");
    commit(&s.0, "move");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(selected_go(&v), fx(&["d", "e"]));
}

#[test]
fn go_a_removed_package_is_full() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    git(&s.0, &["rm", "-q", "e/e.go"]);
    commit(&s.0, "remove e");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(codes(&v), ["package_removed"], "{v}");
    assert_eq!(v["data"]["mode"], "full");
}

#[test]
fn go_a_file_no_package_builds_is_full() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(&s.0, "g/g.go", "//go:build never\n\npackage g\n");
    commit(&s.0, "excluded");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(codes(&v), ["unmatched_path"], "{v}");
}

#[test]
fn go_broken_code_selects_the_package_that_wont_compile() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    // go list reads only the package clause and imports, so a syntax error
    // later in the file still maps to its package, whose tests then fail to
    // build: the breakage shows.
    let (s, base) = go_repo("");
    write(&s.0, "a/a.go", "package a\n\nfunc A( {\n");
    commit(&s.0, "broken");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(selected_go(&v), fx(&["a", "b", "c", "d"]));
}

#[test]
fn go_an_import_that_cant_resolve_fails_closed() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(
        &s.0,
        "e/e.go",
        "package e\n\nimport \"example.com/fx/nowhere\"\n\nfunc E() { nowhere.X() }\n",
    );
    commit(&s.0, "bad import");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(codes(&v), ["adapter_failed"], "{v}");
    assert_eq!(v["data"]["mode"], "full");
}

#[test]
fn go_globals_and_rules() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let rules = r#"{"paths": ["migrations/**"], "select": {"go": ["./b"], "suites": ["db"]}},
                   {"paths": ["**/*.md"], "select": "none"},
                   {"paths": ["proto/**"], "select": "all"},
                   {"paths": ["stale/**"], "select": {"go": ["./nothing/..."]}}"#;
    for (path, want_mode, want_codes, want_go) in [
        ("go.mod", "full", vec!["global_file"], vec![]),
        ("migrations/001.sql", "selective", vec![], vec!["b"]),
        ("docs/guide.md", "selective", vec![], vec![]),
        ("proto/x.proto", "full", vec!["rule_selects_all"], vec![]),
        ("stale/x.txt", "full", vec!["config_invalid"], vec![]),
        ("scripts/x.sh", "full", vec!["unmatched_path"], vec![]),
    ] {
        let (s, base) = go_repo(rules);
        let text = if path == "go.mod" {
            "module example.com/fx\n\ngo 1.22\n"
        } else {
            "x\n"
        };
        write(&s.0, path, text);
        commit(&s.0, path);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], want_mode, "{path}: {v}");
        assert_eq!(codes(&v), want_codes, "{path}");
        assert_eq!(selected_go(&v), fx(&want_go), "{path}");
        if path == "migrations/001.sql" {
            assert_eq!(v["data"]["selected"]["suites"], serde_json::json!(["db"]));
        }
    }
}

#[test]
fn a_config_change_is_global_so_a_pr_cant_exempt_itself() {
    let (s, base) = repo();
    write(&s.0, "scripts/x.sh", "x\n");
    write(
        &s.0,
        ".mdkg/config.json",
        "{\"tool\": \"mdkg\", \"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"01900000-0000-7000-8000-000000000001\", \"affected\": {\"rules\": [{\"paths\": [\"**\"], \"select\": \"none\"}]}}\n",
    );
    commit(&s.0, "exempt everything");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(codes(&v).contains(&"global_file".to_string()));
}

#[test]
fn an_invalid_config_section_is_full() {
    let (s, base) = repo();
    write(
        &s.0,
        ".mdkg/config.json",
        "{\"tool\": \"mdkg\", \"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"01900000-0000-7000-8000-000000000001\", \"affected\": {\"rulez\": []}}\n",
    );
    let base2 = commit(&s.0, "bad config");
    let (_, v) = affected(&s.0, &["--base", &base2]);
    assert_eq!(codes(&v), ["config_invalid"], "{v}");
    let _ = base;
}

/// A Cargo workspace: cli depends on core, tests dev-depends on cli.
fn rust_repo() -> (Scratch, String) {
    let s = scratch();
    test_git::init(&s.0, "main");
    write(
        &s.0,
        ".mdkg/config.json",
        "{\"tool\": \"mdkg\", \"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"01900000-0000-7000-8000-000000000001\"}\n",
    );
    write(
        &s.0,
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
    );
    write(
        &s.0,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 1 }\n");
    write(
        &s.0,
        "crates/cli/Cargo.toml",
        "[package]\nname = \"cli-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\ncore-fx = { path = \"../core\" }\n",
    );
    write(
        &s.0,
        "crates/cli/src/lib.rs",
        "pub fn g() -> u8 { core_fx::f() }\n",
    );
    write(
        &s.0,
        "crates/checks/Cargo.toml",
        "[package]\nname = \"checks-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dev-dependencies]\ncli-fx = { path = \"../cli\" }\n",
    );
    write(&s.0, "crates/checks/src/lib.rs", "\n");
    write(
        &s.0,
        "crates/lone/Cargo.toml",
        "[package]\nname = \"lone-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(&s.0, "crates/lone/src/lib.rs", "\n");
    git(&s.0, &["add", "-A"]);
    git(&s.0, &["commit", "-q", "-m", "base"]);
    let base = git(&s.0, &["rev-parse", "HEAD"]);
    (s, base)
}

#[test]
fn rust_a_crate_selects_itself_and_its_dependents() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    for (path, want_mode, want) in [
        (
            "crates/core/src/lib.rs",
            "selective",
            vec!["checks-fx", "cli-fx", "core-fx"],
        ),
        // A test file only its own target reaches is in no library, so
        // no dependent runs (0.7.2).
        ("crates/cli/tests/it.rs", "selective", vec!["cli-fx"]),
        ("crates/checks/src/lib.rs", "selective", vec!["checks-fx"]),
        // Global: features unify across the workspace.
        ("crates/lone/Cargo.toml", "full", vec![]),
        ("Cargo.toml", "full", vec![]),
        ("Cargo.lock", "full", vec![]),
        ("tools/x.sh", "full", vec![]),
    ] {
        let (s, base) = rust_repo();
        let text = match path {
            "Cargo.toml" => "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n# changed\n",
            "crates/lone/Cargo.toml" => {
                "[package]\nname = \"lone-fx\"\nversion = \"0.0.1\"\nedition = \"2021\"\n"
            }
            _ => "// changed\n",
        };
        write(&s.0, path, text);
        commit(&s.0, path);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], want_mode, "{path}: {v}");
        let rust: Vec<String> = v["data"]["selected"]["rust"]
            .as_array()
            .expect("rust")
            .iter()
            .map(|c| c.as_str().expect("crate").to_string())
            .collect();
        assert_eq!(rust, want, "{path}");
    }
}

#[test]
fn go_the_graph_comes_from_the_head_not_the_checkout() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(selected_go(&v), fx(&["a", "b", "c", "d"]), "{v}");
    let clean = decision(&s.0, &base);
    // Uncommitted: e starts importing a, and c's code is gone.
    write(
        &s.0,
        "e/e.go",
        "package e\n\nimport \"example.com/fx/a\"\n\nfunc E() int { return a.A() }\n",
    );
    fs::remove_file(s.0.join("c/c.go")).expect("remove");
    write(&s.0, "go.mod", "not a go.mod\n");
    assert_eq!(decision(&s.0, &base), clean);
}

#[test]
fn the_written_tree_is_removed_afterwards() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let tmp = scratch();
    let (_, v) = affected_env(
        &s.0,
        &["--base", &base],
        &[("TMPDIR", tmp.0.as_os_str())],
        &[],
    );
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    let left: Vec<_> = fs::read_dir(&tmp.0)
        .expect("read tmp")
        .map(|e| e.expect("entry").file_name())
        .filter(|n| n.to_string_lossy().starts_with("mdkg-affected-"))
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

/// Adds `path` with `text` to the index directly, so a case-insensitive
/// disk can still commit paths that differ only in case.
fn stage(dir: &Path, path: &str, text: &str) {
    let tmp = dir.join(".stage-tmp");
    fs::write(&tmp, text).expect("write");
    let oid = git(dir, &["hash-object", "-w", ".stage-tmp"]);
    fs::remove_file(&tmp).expect("remove");
    git(
        dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{oid},{path}"),
        ],
    );
}

#[test]
fn a_head_tree_that_cant_be_written_faithfully_is_full() {
    let (s, base) = go_repo("");
    stage(&s.0, "e/E.go", "package e\n");
    stage(&s.0, "e/e.GO", "package e\n");
    git(&s.0, &["commit", "-q", "-m", "case twins"]);
    let (code, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(code, 0);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(codes(&v).contains(&"adapter_failed".to_string()), "{v}");
}

#[test]
fn a_symlink_in_the_head_is_full_and_nothing_is_written_through_it() {
    let (s, base) = go_repo("");
    let outside = scratch();
    let target = outside.0.to_str().expect("utf8").to_string();
    // `A` points outside; `a/pwned.txt` would land there through it on a
    // case-insensitive disk.
    let oid = {
        let tmp = s.0.join(".link-tmp");
        fs::write(&tmp, &target).expect("write");
        let oid = git(&s.0, &["hash-object", "-w", ".link-tmp"]);
        fs::remove_file(&tmp).expect("remove");
        oid
    };
    git(
        &s.0,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{oid},A"),
        ],
    );
    stage(&s.0, "a/pwned.txt", "x\n");
    git(&s.0, &["commit", "-q", "-m", "link"]);
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(codes(&v).contains(&"adapter_failed".to_string()), "{v}");
    let leaked: Vec<_> = fs::read_dir(&outside.0).expect("read").collect();
    assert!(leaked.is_empty(), "wrote outside the temporary folder");
}

#[test]
fn a_root_crate_claims_only_its_target_folders() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    for (path, want_mode, want) in [
        ("src/lib.rs", "selective", vec!["app-fx"]),
        ("fixtures/data.json", "full", vec![]),
        ("scripts/ci.sh", "full", vec![]),
    ] {
        let (s, _) = rust_repo();
        write(
            &s.0,
            "Cargo.toml",
            "[package]\nname = \"app-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
        );
        write(&s.0, "src/lib.rs", "\n");
        write(&s.0, "fixtures/data.json", "{}\n");
        let base = commit(&s.0, "root crate");
        write(&s.0, path, "// changed\n");
        commit(&s.0, path);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], want_mode, "{path}: {v}");
        assert_eq!(
            v["data"]["selected"]["rust"],
            serde_json::json!(want),
            "{path}"
        );
    }
}

#[test]
fn go_imports_in_excluded_files_count() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, _) = go_repo("");
    // e's tests, under a tag no default build sets, import a; another OS's
    // file in d imports c.
    write(
        &s.0,
        "e/e_integration_test.go",
        "//go:build integration\n\npackage e\n\nimport (\n\t\"testing\"\n\n\t\"example.com/fx/a\" // the tagged test's import\n)\n\nfunc TestE(t *testing.T) { _ = a.A() }\n",
    );
    write(
        &s.0,
        "d/d_plan9.go",
        "package d\n\nimport /* c */ \"example.com/fx/c\"\n\nvar _ = c.C\n",
    );
    let base = commit(&s.0, "excluded files");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(selected_go(&v), fx(&["a", "b", "c", "d", "e"]), "{v}");
    // A change to an excluded file selects its package.
    write(
        &s.0,
        "e/e_integration_test.go",
        "//go:build integration\n\npackage e\n",
    );
    let head = commit(&s.0, "edit the tagged test");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(selected_go(&v), fx(&["e"]), "{v}");
}

#[test]
fn go_the_modules_top_folder_files_arent_its_packages() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, _) = go_repo("");
    write(&s.0, "main.go", "package main\n\nfunc main() {}\n");
    write(&s.0, "Makefile", "all:\n");
    let base = commit(&s.0, "root package");
    write(&s.0, "Makefile", "all:\n\techo\n");
    commit(&s.0, "Makefile");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(codes(&v), ["unmatched_path"], "{v}");
}

#[test]
fn a_full_answer_with_a_tool_error_is_the_same_every_run() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(&s.0, "x/x.go", "package x\n");
    write(&s.0, "x/y.go", "package y\n");
    commit(&s.0, "two packages in one folder");
    let (_, one) = affected(&s.0, &["--base", &base]);
    let (_, two) = affected(&s.0, &["--base", &base]);
    assert_eq!(one["data"]["mode"], "full", "{one}");
    assert_eq!(one, two);
    assert!(!one.to_string().contains("mdkg-affected-"), "{one}");
}

#[test]
fn go_a_folder_go_list_doesnt_report_makes_its_dependencies_full() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, _) = go_repo("");
    // Every file of e2e is excluded by default; its tests import a.
    write(
        &s.0,
        "e2e/e2e_test.go",
        "//go:build integration\n\npackage e2e\n\nimport (\n\t\"testing\"\n\n\t\"example.com/fx/a\"\n)\n\nfunc TestE2E(t *testing.T) { _ = a.A() }\n",
    );
    // A generator nothing builds: its imports don't count, and it parses
    // as nothing.
    write(
        &s.0,
        "gen/gen.go",
        "//go:build ignore\n\npackage {{.Name}}\n\nimport \"example.com/fx/e\"\n",
    );
    let base = commit(&s.0, "tagged package");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(codes(&v), ["unmatched_path"], "{v}");
    // e is imported only by the ignored generator: still selective.
    write(&s.0, "e/e.go", "package e\n\nfunc E() int { return 7 }\n");
    let head = commit(&s.0, "change e");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(selected_go(&v), fx(&["e"]));
}

#[test]
fn go_the_callers_go_environment_doesnt_change_the_answer() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let clean = decision(&s.0, &base);
    for (k, v) in [
        ("GO111MODULE", "off"),
        ("GOFLAGS", "-tags=integration -mod=mod"),
        ("GOOS", "windows"),
        ("CGO_ENABLED", "0"),
    ] {
        let (_, got) = affected_env(&s.0, &["--base", &base], &[(k, OsStr::new(v))], &[]);
        assert_eq!(got["data"], clean, "{k}={v}");
    }
}

#[test]
fn a_root_target_deep_in_a_folder_claims_only_its_own_folder() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_repo();
    write(
        &s.0,
        "Cargo.toml",
        "[package]\nname = \"app-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"tool\"\npath = \"tools/tool/main.rs\"\n\n[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
    );
    write(&s.0, "tools/tool/main.rs", "fn main() {}\n");
    write(&s.0, "tools/data/x.json", "{}\n");
    commit(&s.0, "deep bin");
    for (path, want_mode) in [
        ("tools/tool/main.rs", "selective"),
        ("tools/data/x.json", "full"),
    ] {
        write(&s.0, path, "// changed\n");
        let head = commit(&s.0, path);
        let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
        assert_eq!(v["data"]["mode"], want_mode, "{path}: {v}");
    }
}

#[test]
fn go_excluded_files_at_the_modules_top_count_too() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, _) = go_repo("");
    write(
        &s.0,
        "e2e_test.go",
        "//go:build integration\n\npackage fx_test\n\nimport (\n\t\"testing\"\n\n\t\"example.com/fx/a\"\n)\n\nfunc TestE2E(t *testing.T) { _ = a.A() }\n",
    );
    // A typo Go reads as a plain comment: the file builds on windows, so its
    // imports count.
    write(
        &s.0,
        "w/w_windows.go",
        "//go:buildignore\n\npackage w\n\nimport \"example.com/fx/e\"\n\nvar _ = e.E\n",
    );
    write(&s.0, "w/w.go", "package w\n");
    let base = commit(&s.0, "top-level tagged test");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    write(&s.0, "e/e.go", "package e\n\nfunc E() int { return 9 }\n");
    let head = commit(&s.0, "change e");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(selected_go(&v), fx(&["e", "w"]), "{v}");
}

#[test]
fn a_target_outside_its_crate_claims_its_folder() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_repo();
    write(
        &s.0,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[[test]]\nname = \"shared\"\npath = \"../../conformance/run.rs\"\n",
    );
    write(&s.0, "conformance/run.rs", "mod common;\n");
    write(&s.0, "conformance/common/mod.rs", "\n");
    commit(&s.0, "shared test");
    write(&s.0, "conformance/common/mod.rs", "// changed\n");
    let head = commit(&s.0, "change the shared module");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    // Only the shared test's tree reaches the module (0.7.2), so neither
    // core-fx's dependents nor its other targets run.
    assert_eq!(
        v["data"]["selected"]["rust"],
        serde_json::json!(["core-fx"])
    );
    assert_eq!(plan(&v), [scope("core-fx", "test", "shared")], "{v}");
}

#[test]
fn an_outside_target_claims_only_rust_files_and_a_missing_one_is_full() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_repo();
    // core's test lives beside the crates; lone reads a fixture there.
    write(
        &s.0,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[[test]]\nname = \"shared\"\npath = \"../shared_test.rs\"\n",
    );
    write(&s.0, "crates/shared_test.rs", "\n");
    write(&s.0, "crates/lone/fixtures/data.json", "{}\n");
    commit(&s.0, "outside test");
    write(&s.0, "crates/lone/fixtures/data.json", "{\"x\": 1}\n");
    let head = commit(&s.0, "change the fixture");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(v["data"]["mode"], "full", "a fixture isn't a .rs file: {v}");
    // The outside target's file goes missing: cargo still lists it.
    git(&s.0, &["rm", "-q", "crates/shared_test.rs"]);
    let head = commit(&s.0, "drop the shared test");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(codes(&v).contains(&"adapter_failed".to_string()), "{v}");
}

#[test]
fn go_writes_nothing_in_the_callers_home() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let home = scratch();
    let real_home = std::env::var_os("HOME").unwrap_or_default();
    // The module cache lives under the real HOME; pass it on.
    let cache = Path::new(&real_home).join("go/pkg/mod");
    let (_, v) = affected_env(
        &s.0,
        &["--base", &base],
        &[
            ("HOME", home.0.as_os_str()),
            ("GOMODCACHE", cache.as_os_str()),
        ],
        &[],
    );
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    let written: Vec<_> = fs::read_dir(&home.0).expect("read").collect();
    assert!(written.is_empty(), "go wrote in HOME: {written:?}");
}

#[test]
fn cargo_redirections_make_the_run_full() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    for (path, text) in [
        (
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n\n[patch.crates-io]\ncore-fx = { path = \"crates/core\" }\n",
        ),
        (".cargo/config.toml", "paths = [\"crates/core\"]\n"),
    ] {
        let (s, _) = rust_repo();
        write(&s.0, path, text);
        commit(&s.0, "redirect");
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
        let head = commit(&s.0, "change core");
        let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
        assert_eq!(v["data"]["mode"], "full", "{path}: {v}");
        assert!(
            codes(&v).contains(&"adapter_failed".to_string()),
            "{path}: {v}"
        );
    }
}

#[test]
fn a_cargo_config_of_runners_and_codegen_flags_stays_selective() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_repo();
    write(
        &s.0,
        ".cargo/config.toml",
        "[target.aarch64-apple-darwin]\nrunner = \".cargo/run.sh\"\nrustflags = [\"-C\", \"split-debuginfo=packed\"]\n",
    );
    commit(&s.0, "a target runner");
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    let head = commit(&s.0, "change core");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
}

/// A runner naming a script in the real checkout by absolute path makes
/// the run full: `affected` reads a private snapshot of the commit, so the
/// path never names the snapshot, but a later change to the script would
/// change how every test starts. A path into the checkout's `.cargo/`
/// stays selective.
#[test]
fn a_cargo_runner_naming_a_checkout_script_by_absolute_path_is_full() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    for (script, mode) in [("scripts/run.sh", "full"), (".cargo/run.sh", "selective")] {
        let (s, _) = rust_repo();
        write(&s.0, script, "#!/bin/sh\nexec \"$@\"\n");
        let absolute = s.0.join(script);
        write(
            &s.0,
            ".cargo/config.toml",
            &format!(
                "[target.aarch64-apple-darwin]\nrunner = [\"/bin/sh\", {:?}]\n\n[target.x86_64-unknown-linux-gnu]\nrunner = [\"/bin/sh\", {:?}]\n",
                absolute.display().to_string(),
                absolute.display().to_string()
            ),
        );
        commit(&s.0, "a runner by absolute path");
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
        let head = commit(&s.0, "change core");
        let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
        assert_eq!(v["data"]["mode"], mode, "{script}: {v}");
        if mode == "full" {
            assert!(
                codes(&v).contains(&"adapter_failed".to_string()),
                "{script}: {v}"
            );
        }
    }
}

#[test]
fn a_data_file_an_outside_target_can_read_is_full() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_repo();
    write(
        &s.0,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[[test]]\nname = \"shared\"\npath = \"../lone/tests/shared/run.rs\"\n",
    );
    write(
        &s.0,
        "crates/lone/tests/shared/run.rs",
        "const D: &str = include_str!(\"data.txt\");\n",
    );
    write(&s.0, "crates/lone/tests/shared/data.txt", "1\n");
    commit(&s.0, "shared test reads data");
    write(&s.0, "crates/lone/tests/shared/data.txt", "2\n");
    let head = commit(&s.0, "change the data");
    let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
}

#[test]
fn go_leaves_nothing_behind_in_the_temporary_folder() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, base) = go_repo("");
    write(&s.0, "a/a.go", "package a\n\nfunc A() int { return 2 }\n");
    commit(&s.0, "change a");
    let tmp = scratch();
    let (_, v) = affected_env(
        &s.0,
        &["--base", &base],
        &[("TMPDIR", tmp.0.as_os_str())],
        &[],
    );
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    // A process go left running (its telemetry uploader) would write here
    // after the run.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let left: Vec<_> = fs::read_dir(&tmp.0)
        .expect("read")
        .map(|e| e.expect("entry").file_name())
        .collect();
    // Apple's tool shims can create this cache in TMPDIR in a sandbox.
    // It belongs to xcrun, not mdkg's snapshot or Go's telemetry process.
    let left: Vec<_> = left
        .into_iter()
        .filter(|name| !(cfg!(target_os = "macos") && name == "xcrun_db"))
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

#[test]
fn an_excluded_path_crate_and_quoted_patches_are_full() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    type Setup = fn(&Path);
    let cases: [(&str, Setup); 3] = [
        ("excluded path crate", |d| {
            write(
                d,
                "Cargo.toml",
                "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\nexclude = [\"tools/helper\"]\n",
            );
            write(
                d,
                "tools/helper/Cargo.toml",
                "[package]\nname = \"helper-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\ncore-fx = { path = \"../../crates/core\" }\n",
            );
            write(d, "tools/helper/src/lib.rs", "\n");
            write(
                d,
                "crates/lone/Cargo.toml",
                "[package]\nname = \"lone-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\nhelper-fx = { path = \"../../tools/helper\" }\n",
            );
        }),
        ("quoted patch", |d| {
            write(
                d,
                "Cargo.toml",
                "\u{feff}[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n\n[\"patch\".crates-io]\ncore-fx = { path = \"crates/core\" }\n",
            );
        }),
        ("toolchain by path", |d| {
            write(
                d,
                "rust-toolchain.toml",
                "[toolchain]\npath = \"/nonexistent/toolchain\"\n",
            );
        }),
    ];
    for (case, setup) in cases {
        let (s, _) = rust_repo();
        setup(&s.0);
        commit(&s.0, case);
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 3 }\n");
        let head = commit(&s.0, "change core");
        let (_, v) = affected(&s.0, &["--base", &format!("{head}^")]);
        assert_eq!(v["data"]["mode"], "full", "{case}: {v}");
        if case == "excluded path crate" {
            // The relative path passes preflight. Metadata itself must reject
            // this nonmember rather than silently lose its dependency edges.
            assert!(
                v["data"]["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|reason| {
                        reason["detail"]
                            .as_str()
                            .unwrap()
                            .contains("a crate that isn't a workspace member")
                    }),
                "{v}"
            );
        }
    }
}

#[test]
fn v07_graph_document_rules_select_checks() {
    let (s, _) = repo();
    let path = s.0.join(".mdkg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["affected"] = serde_json::json!({"version": 1, "rules": [
        {"paths": [".mdkg/work/**"], "select": {"suites": ["graph-checks"]}}
    ]});
    write(&s.0, ".mdkg/config.json", &config.to_string());
    let base = commit(&s.0, "graph checks rule");
    // Verify the fixture is a graph the current format reads: its
    // authority, as the planner's rules read it, and its seeded node,
    // read through the kernel in this process.
    if let Err(e) = mdkg_session::orchestration::authority(&s.0) {
        panic!("the 0.7 fixture's authority: {}: {}", e.code, e.message);
    }
    let graph = mdkg_api::Kernel::new(mdkg_api::Options::default())
        .open(&s.0, mdkg_api::OpenOptions::default())
        .unwrap_or_else(|e| panic!("the 0.7 fixture's graph: {e}"));
    let call = graph
        .call(mdkg_api::Caller::this_process())
        .unwrap_or_else(|e| panic!("a call on the 0.7 fixture: {e}"));
    let shown = call.run(
        "node.show",
        &mdkg_api::Request {
            op: "node.show",
            body: serde_json::json!({"id": "task-01900000-0000-7000-8000-000000000002"}),
        },
    );
    assert_eq!(shown.failure, None, "{:?}", shown.diagnostics);
    let node = s.0.join(".mdkg/work/task-fixture.md");
    let text = fs::read_to_string(&node)
        .unwrap()
        .replace("Fixture body.", "Updated body.");
    fs::write(node, text).unwrap();
    commit(&s.0, "update graph document");
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        v["data"]["selected"]["suites"],
        serde_json::json!(["graph-checks"])
    );
    assert_eq!(v["data"]["paths"][0]["path"], ".mdkg/work/task-fixture.md");
}

#[test]
fn unmapped_v07_graph_document_is_full() {
    let (s, base) = repo();
    let path = s.0.join(".mdkg/work/task-fixture.md");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("Fixture body.", "Updated body.");
    fs::write(path, text).unwrap();
    commit(&s.0, "unmapped graph document");
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "full");
    assert_eq!(codes(&v), ["unmatched_path"]);
    assert_eq!(
        v["data"]["selected"],
        serde_json::json!({"go": [], "rust": [], "rust_targets": [], "suites": []})
    );
}

#[test]
fn graph_ref_rules_apply_to_code_without_a_graph_checkout() {
    let (s, _) = repo();
    let path = s.0.join(".mdkg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["affected"] = serde_json::json!({"rules": [
        {"paths": ["app/**"], "select": {"suites": ["graph-checks"]}}
    ]});
    write(&s.0, ".mdkg/config.json", &config.to_string());
    let graph = commit(&s.0, "graph rules");
    git(&s.0, &["update-ref", "refs/heads/mdkg-graph", &graph]);
    git(&s.0, &["rm", "-q", "-r", ".mdkg"]);
    let base = commit(&s.0, "code without graph");
    write(&s.0, "app/change.txt", "code\n");
    let head = commit(&s.0, "code change");
    git(&s.0, &["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
    git(
        &s.0,
        &[
            "config",
            "mdkg.graph.01900000-0000-7000-8000-000000000001.ref",
            "refs/heads/mdkg-graph",
        ],
    );
    assert!(!s.0.join(".mdkg").exists());

    // Invoke from a subdirectory: it is not itself the graph root.
    let (exit, selected) = affected(&s.0.join("app"), &["--base", &base, "--head", &head]);
    assert_eq!(exit, 0, "{selected}");
    assert_eq!(selected["data"]["mode"], "selective", "{selected}");
    assert_eq!(selected["data"]["head"]["sha"], head);
    assert_eq!(selected["data"]["paths"][0]["path"], "app/change.txt");
    assert_eq!(
        selected["data"]["selected"]["suites"],
        serde_json::json!(["graph-checks"])
    );

    // Neither a checkout edit nor a missing authority may change the source
    // to that edit. The latter must conservatively request the full suite.
    write(&s.0, ".mdkg/config.json", "not JSON");
    assert_eq!(
        affected(&s.0, &["--base", &base, "--head", &head]).1,
        selected
    );
    git(&s.0, &["update-ref", "-d", "refs/heads/mdkg-graph"]);
    let (_, missing) = affected(&s.0, &["--base", &base, "--head", &head]);
    assert_eq!(missing["data"]["mode"], "full", "{missing}");
    assert!(codes(&missing).contains(&"config_invalid".to_string()));
}

#[test]
fn inherited_git_overrides_cannot_redirect_affected_to_another_repository() {
    let (s, base) = repo();
    let other = scratch();
    test_git::init(&other.0, "main");
    git(&s.0, &["update-ref", "refs/heads/mdkg-graph", &base]);
    git(&s.0, &["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
    git(
        &s.0,
        &[
            "config",
            "mdkg.graph.01900000-0000-7000-8000-000000000001.ref",
            "refs/heads/mdkg-graph",
        ],
    );
    let expected = affected(&s.0, &["--base", &base]);
    assert_eq!(expected.1["data"]["mode"], "selective");
    let git_dir = other.0.join(".git");
    let index = other.0.join("other-index");
    let (code, actual) = affected_env(
        &s.0,
        &["--base", &base],
        &[
            ("GIT_DIR", git_dir.as_os_str()),
            ("GIT_WORK_TREE", other.0.as_os_str()),
            ("GIT_COMMON_DIR", git_dir.as_os_str()),
            ("GIT_INDEX_FILE", index.as_os_str()),
            ("GIT_CONFIG_COUNT", OsStr::new("1")),
            ("GIT_CONFIG_KEY_0", OsStr::new("core.worktree")),
            ("GIT_CONFIG_VALUE_0", other.0.as_os_str()),
        ],
        &[],
    );
    assert_eq!(code, expected.0, "{actual}");
    assert_eq!(actual, expected.1);
    assert!(!other.0.join("other-index").exists());
}

#[test]
fn checkout_config_never_changes_the_committed_decision() {
    let (s, base) = repo();
    let expected = affected(&s.0, &["--base", &base]);
    assert_eq!(expected.1["data"]["mode"], "selective");
    for text in ["not JSON", "[]", r#"{"schema_version":999}"#] {
        write(&s.0, ".mdkg/config.json", text);
        assert_eq!(affected(&s.0, &["--base", &base]), expected);
    }
    fs::remove_file(s.0.join(".mdkg/config.json")).unwrap();
    assert_eq!(affected(&s.0, &["--base", &base]), expected);
}

#[test]
fn invalid_committed_graph_configs_fail_closed() {
    let (s, _) = repo();
    for text in [
        "not JSON",
        "[]",
        "null",
        r#"{"schema_version":999}"#,
        r#"{"schema_version":2}"#,
        r#"{"schema_version":3,"format_version":"0.8","graph_id":"01900000-0000-7000-8000-000000000001"}"#,
        r#"{"schema_version":3,"format_version":"0.7"}"#,
    ] {
        write(&s.0, ".mdkg/config.json", text);
        let head = commit(&s.0, "invalid committed config");
        let (exit, v) = affected(&s.0, &["--base", &head]);
        assert_eq!(exit, 0, "{v}");
        assert_eq!(v["data"]["mode"], "full", "{v}");
        assert_eq!(codes(&v), ["config_invalid"], "{v}");
        assert_eq!(
            v["data"]["selected"],
            serde_json::json!({"go": [], "rust": [], "rust_targets": [], "suites": []})
        );
    }
    fs::remove_file(s.0.join(".mdkg/config.json")).unwrap();
    let head = commit(&s.0, "missing committed config");
    let (exit, v) = affected(&s.0, &["--base", &head]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(codes(&v), ["config_invalid"]);
}

#[cfg(unix)]
fn assert_cargo_not_invoked(dir: &Path, base: &str) {
    assert_tool_not_invoked(dir, base, "cargo");
}

#[cfg(unix)]
fn assert_tool_not_invoked(dir: &Path, base: &str, tool: &str) -> Value {
    use std::os::unix::fs::PermissionsExt;
    let tools = scratch();
    let marker = tools.0.join("called");
    let tool_path = tools.0.join(tool);
    fs::write(
        &tool_path,
        format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display()),
    )
    .expect("write tool sentinel");
    fs::set_permissions(&tool_path, fs::Permissions::from_mode(0o755))
        .expect("make tool sentinel executable");
    let path_env = std::env::join_paths(std::iter::once(tools.0.clone()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("fixture PATH");
    let (_, v) = affected_env(
        dir,
        &["--base", base],
        &[("PATH", path_env.as_os_str())],
        &[],
    );
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(
        !marker.exists(),
        "{tool} ran before the redirection was refused"
    );
    v
}

#[cfg(unix)]
#[test]
fn review_escaped_toml_guards_run_before_cargo() {
    let cases = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[\"pat\\u0063h\".crates-io]\ncore-fx = { path = \"crates/core\" }\n",
        ),
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[\"repl\\u0061ce\"]\n\"core-fx:0.0.0\" = { path = \"crates/core\" }\n",
        ),
        (
            "rust-toolchain.toml",
            "[toolchain]\n\"pa\\u0074h\" = \"/nonexistent/toolchain\"\n",
        ),
        (
            "rust-toolchain",
            "\"toolch\\u0061in\" = { \"pa\\u0074h\" = \"/nonexistent/toolchain\" }\n",
        ),
    ];
    for (path, text) in cases {
        let (s, _) = rust_repo();
        write(&s.0, path, text);
        let base = commit(&s.0, "escaped redirection");
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
        commit(&s.0, "change core");
        assert_cargo_not_invoked(&s.0, &base);
    }
}

#[test]
fn review_external_rust_dependency_is_full() {
    if !have("cargo") {
        return;
    }
    let (s, _) = rust_repo();
    let bridge = scratch();
    write(
        &bridge.0,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"bridge\"\nversion = \"0.0.0\"\n[dependencies]\ncore-fx = {{ path = {:?} }}\n",
            s.0.join("crates/core").to_str().unwrap()
        ),
    );
    write(&bridge.0, "src/lib.rs", "pub fn bridge() {}\n");
    write(
        &s.0,
        "crates/cli/Cargo.toml",
        &format!(
            "[package]\nname = \"cli-fx\"\nversion = \"0.0.0\"\n[dependencies]\nbridge = {{ path = {:?} }}\n",
            bridge.0.to_str().unwrap()
        ),
    );
    let base = commit(&s.0, "external bridge");
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    commit(&s.0, "change core");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(codes(&v).contains(&"adapter_failed".to_string()), "{v}");
}

#[test]
fn review_go_source_selects_its_embed_owners() {
    if !have("go") {
        return;
    }
    let (s, _) = go_repo("");
    write(
        &s.0,
        "p/p.go",
        "package p\nimport _ \"embed\"\n//go:embed child/value.go\nvar Value string\n",
    );
    write(&s.0, "p/child/value.go", "package child\nconst Value = 1\n");
    write(
        &s.0,
        "q/q.go",
        "package q\nimport \"example.com/fx/p\"\nvar Value = p.Value\n",
    );
    let base = commit(&s.0, "embedded Go source");
    write(&s.0, "p/child/value.go", "package child\nconst Value = 2\n");
    commit(&s.0, "change embedded Go source");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(selected_go(&v), fx(&["p", "p/child", "q"]), "{v}");
}

#[test]
fn review_deleted_embed_with_surviving_files_is_full() {
    if !have("go") {
        return;
    }
    let (s, _) = go_repo("");
    write(
        &s.0,
        "p/p.go",
        "package p\nimport \"embed\"\n//go:embed child/*.txt\nvar Values embed.FS\n",
    );
    write(&s.0, "p/child/child.go", "package child\n");
    write(&s.0, "p/child/first.txt", "first\n");
    write(&s.0, "p/child/second.txt", "second\n");
    let base = commit(&s.0, "embedded assets");
    fs::remove_file(s.0.join("p/child/first.txt")).unwrap();
    commit(&s.0, "delete one embedded asset");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
}

#[test]
fn review_build_excluded_embeds_are_full() {
    if !have("go") {
        return;
    }
    for listed in [true, false] {
        let (s, _) = go_repo(r#"{"paths":["**"],"select":"none"}"#);
        if listed {
            write(&s.0, "p/p.go", "package p\n");
        }
        write(
            &s.0,
            "p/p_windows.go",
            "package p\nimport _ \"embed\"\n//go:embed child/value.txt\nvar Value string\n",
        );
        write(&s.0, "p/child/child.go", "package child\n");
        write(&s.0, "p/child/value.txt", "first\n");
        let base = commit(&s.0, "platform embed");
        write(&s.0, "p/child/value.txt", "second\n");
        commit(&s.0, "change platform asset");
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], "full", "{v}");
    }
}

#[test]
fn review_duplicate_go_modules_are_full() {
    if !have("go") {
        return;
    }
    let (s, _) = repo();
    for module in ["a", "b"] {
        write(
            &s.0,
            &format!("{module}/go.mod"),
            "module example.com/duplicate\n\ngo 1.21\n",
        );
        write(
            &s.0,
            &format!("{module}/pkg/pkg.go"),
            "package pkg\nconst Value = 1\n",
        );
    }
    let base = commit(&s.0, "independent modules with the same import path");
    write(&s.0, "a/pkg/pkg.go", "package pkg\nconst Value = 2\n");
    commit(&s.0, "change first module");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
}

#[test]
fn review_changed_gitlinks_override_none_rules() {
    for case in ["add", "update", "delete", "rename", "to_blob", "from_blob"] {
        let (s, object) = repo();
        let mut config: Value =
            serde_json::from_slice(&fs::read(s.0.join(".mdkg/config.json")).unwrap()).unwrap();
        config["affected"] = serde_json::json!({"rules":[{"paths":["**"],"select":"none"}]});
        write(&s.0, ".mdkg/config.json", &config.to_string());
        let other_object = commit(&s.0, "none rule");
        if case == "from_blob" {
            write(&s.0, "plugin", "before\n");
            commit(&s.0, "ordinary file");
        } else if case != "add" {
            git(
                &s.0,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{object},plugin"),
                ],
            );
            git(&s.0, &["commit", "-qm", "base gitlink"]);
        }
        let base = git(&s.0, &["rev-parse", "HEAD"]);
        match case {
            "delete" => {
                git(&s.0, &["update-index", "--force-remove", "plugin"]);
            }
            "rename" => {
                git(&s.0, &["update-index", "--force-remove", "plugin"]);
                git(
                    &s.0,
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        &format!("160000,{object},renamed"),
                    ],
                );
            }
            "to_blob" => {
                git(&s.0, &["update-index", "--force-remove", "plugin"]);
                write(&s.0, "plugin", "after\n");
                git(&s.0, &["add", "plugin"]);
            }
            _ => {
                git(
                    &s.0,
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        &format!("160000,{other_object},plugin"),
                    ],
                );
            }
        }
        git(&s.0, &["commit", "-qm", "change gitlink"]);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], "full", "{case}: {v}");
    }
}

#[cfg(unix)]
#[test]
fn review_external_manifest_paths_never_invoke_cargo() {
    let cases = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/**/../../outside\"]\n",
        ),
        ("Cargo.toml", "[workspace]\nmembers = [\"../outside\"]\n"),
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nbridge = { path = \"/outside\" }\n",
        ),
        ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n[["),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\n[dependencies]\nbridge = { path = \"../../../outside\" }\n",
        ),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\n[target.'cfg(unix)'.build-dependencies.bridge]\npath = \"../../../outside\"\n",
        ),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nworkspace = \"../../../outside\"\n",
        ),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nbuild = \"../../../outside.rs\"\n",
        ),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\n[lib]\npath = \"../../../outside.rs\"\n",
        ),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\n[[bin]]\nname = \"outside\"\npath = \"../../../outside.rs\"\n",
        ),
        (
            "crates/core/Cargo.toml",
            "bin = [{ name = 'outside', path = '/outside.rs' }]\n[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\n",
        ),
    ];
    for (path, text) in cases {
        let (s, _) = rust_repo();
        write(&s.0, path, text);
        let base = commit(&s.0, "outside manifest path");
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
        commit(&s.0, "change core");
        assert_cargo_not_invoked(&s.0, &base);
    }
}

#[cfg(unix)]
#[test]
fn round3_legacy_dependencies_never_invoke_cargo() {
    for scope in ["", "target.'cfg(unix)'.", "target.'cfg(windows)'."] {
        for key in ["dev_dependencies", "build_dependencies"] {
            let (s, _) = rust_repo();
            write(
                &s.0,
                "crates/core/Cargo.toml",
                &format!(
                    "[package]\nname = 'core-fx'\nversion = '0.0.0'\nedition = '2021'\n[{scope}{key}.bridge]\npath = '/outside'\n"
                ),
            );
            let base = commit(&s.0, "legacy dependency path");
            write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
            commit(&s.0, "change core");
            assert_cargo_not_invoked(&s.0, &base);
        }
    }
}

#[test]
fn round3_confined_legacy_aliases_preserve_dependency_selection() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_repo();
    for (path, before, after) in [
        ("crates/core/Cargo.toml", "[package]", "[project]"),
        (
            "crates/cli/Cargo.toml",
            "[dependencies]",
            "[target.'cfg(windows)'.build_dependencies]",
        ),
        (
            "crates/checks/Cargo.toml",
            "[dev-dependencies]",
            "[dev_dependencies]",
        ),
    ] {
        let text = fs::read_to_string(s.0.join(path))
            .unwrap()
            .replace(before, after);
        write(&s.0, path, &text);
    }
    let base = commit(&s.0, "confined legacy manifest aliases");
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    commit(&s.0, "change core");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        v["data"]["selected"]["rust"],
        serde_json::json!(["checks-fx", "cli-fx", "core-fx"])
    );
}

#[cfg(unix)]
#[test]
fn round3_project_alias_never_invokes_cargo() {
    for key in ["workspace", "build"] {
        let (s, _) = rust_repo();
        write(
            &s.0,
            "crates/core/Cargo.toml",
            &format!(
                "[project]\nname = 'core-fx'\nversion = '0.0.0'\nedition = '2021'\n{key} = '/outside'\n"
            ),
        );
        let base = commit(&s.0, "legacy project path");
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
        commit(&s.0, "change core");
        assert_cargo_not_invoked(&s.0, &base);
    }
}

#[cfg(unix)]
#[test]
fn round3_case_variant_manifest_never_invokes_cargo() {
    for name in ["cargo.toml", "CARGO.TOML", "Cargo.Toml"] {
        let (s, _) = rust_repo();
        write(
            &s.0,
            &format!("crates/extra/{name}"),
            "[package]\nname = 'extra-fx'\nversion = '0.0.0'\nedition = '2021'\n[dependencies.bridge]\npath = '/outside'\n",
        );
        write(&s.0, "crates/extra/src/lib.rs", "pub fn extra() {}\n");
        let base = commit(&s.0, "case variant manifest");
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
        commit(&s.0, "change core");
        // Reject consistently on every host: Cargo would follow this manifest
        // on a case-insensitive filesystem, regardless of this test host.
        assert_cargo_not_invoked(&s.0, &base);
    }
}

#[cfg(unix)]
#[test]
fn root_manifest_case_variants_override_none_rules_before_cargo() {
    for name in ["cargo.toml", "CARGO.TOML", "Cargo.Toml"] {
        let (s, _) = rust_repo();
        // Use two renames so Git records the case change even on a
        // case-insensitive filesystem. There is no Go module in this fixture
        // to trigger snapshot creation on the Rust adapter's behalf.
        git(&s.0, &["mv", "Cargo.toml", "renaming-manifest"]);
        git(&s.0, &["mv", "renaming-manifest", name]);
        let mut config: Value =
            serde_json::from_slice(&fs::read(s.0.join(".mdkg/config.json")).unwrap()).unwrap();
        config["affected"] = serde_json::json!({"rules":[{"paths":["**"],"select":"none"}]});
        write(&s.0, ".mdkg/config.json", &config.to_string());
        let base = commit(&s.0, "root manifest case and none rule");
        write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
        commit(&s.0, "change core");
        assert_cargo_not_invoked(&s.0, &base);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(codes(&v), ["adapter_failed"], "{name}: {v}");
        assert!(
            v["data"]["reasons"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("noncanonical casing"),
            "{name}: {v}"
        );
        assert_eq!(
            v["data"]["selected"],
            serde_json::json!({"go":[],"rust":[],"rust_targets":[],"suites":[]})
        );
    }
}

#[test]
fn removed_case_variant_manifests_override_none_rules_without_an_adapter() {
    for path in [
        "cargo.toml",
        "crates/extra/CARGO.TOML",
        "GO.MOD",
        "tools/Go.Mod",
    ] {
        for action in ["delete", "rename"] {
            let (s, _) = repo();
            let mut config: Value =
                serde_json::from_slice(&fs::read(s.0.join(".mdkg/config.json")).unwrap()).unwrap();
            config["affected"] = serde_json::json!({"rules":[{"paths":["**"],"select":"none"}]});
            write(&s.0, ".mdkg/config.json", &config.to_string());
            write(
                &s.0,
                path,
                "[package]\nname = 'removed'\nversion = '0.0.0'\n",
            );
            let base = commit(&s.0, "case variant manifest before removal");
            if action == "delete" {
                fs::remove_file(s.0.join(path)).unwrap();
            } else {
                git(&s.0, &["mv", path, "retired-manifest.txt"]);
            }
            commit(&s.0, "remove manifest");
            let (_, v) = affected(&s.0, &["--base", &base]);
            assert_eq!(v["data"]["mode"], "full", "{path} {action}: {v}");
            assert_eq!(codes(&v), ["global_file"], "{path} {action}: {v}");
        }
    }
}

#[cfg(unix)]
#[test]
fn round5_go_module_case_variants_override_none_rules_before_go() {
    for dir in ["", "z/"] {
        for name in ["GO.MOD", "Go.mod", "go.Mod"] {
            let (s, _) = repo();
            let mut config: Value =
                serde_json::from_slice(&fs::read(s.0.join(".mdkg/config.json")).unwrap()).unwrap();
            config["affected"] = serde_json::json!({"rules":[{"paths":["**"],"select":"none"}]});
            write(&s.0, ".mdkg/config.json", &config.to_string());
            if !dir.is_empty() {
                // Validate every manifest before loading even the first
                // canonical module, which sorts before z/.
                write(&s.0, "a/go.mod", "module example.com/a\n\ngo 1.21\n");
                write(&s.0, "a/a.go", "package a\n");
            }
            write(
                &s.0,
                &format!("{dir}{name}"),
                "module example.com/fx\n\ngo 1.21\n",
            );
            let source = format!("{dir}pkg/p.go");
            write(&s.0, &source, "package p\nconst N = 1\n");
            let base = commit(&s.0, "case variant Go module");
            write(&s.0, &source, "package p\nconst N = 2\n");
            commit(&s.0, "change Go source");
            let v = assert_tool_not_invoked(&s.0, &base, "go");
            assert_eq!(codes(&v), ["adapter_failed"], "{dir}{name}: {v}");
            assert!(
                v["data"]["reasons"][0]["detail"]
                    .as_str()
                    .unwrap()
                    .contains("noncanonical casing"),
                "{dir}{name}: {v}"
            );
        }
    }
}

#[test]
fn round5_builtin_global_case_variants_override_none_rules() {
    for path in [
        "cargo.lock",
        "testdata/cargo.toml",
        "docs/Cargo.toml",
        "Go.sum",
        "Rust-Toolchain.toml",
        "GO.WORK",
        ".CARGO/CONFIG.TOML",
        ".GITHUB/WORKFLOWS/test.yml",
    ] {
        let (s, _) = repo();
        let mut config: Value =
            serde_json::from_slice(&fs::read(s.0.join(".mdkg/config.json")).unwrap()).unwrap();
        config["affected"] = serde_json::json!({"rules":[{"paths":["**"],"select":"none"}]});
        write(&s.0, ".mdkg/config.json", &config.to_string());
        write(&s.0, path, "before\n");
        let base = commit(&s.0, "case variant global file");
        write(&s.0, path, "after\n");
        commit(&s.0, "change global file");
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], "full", "{path}: {v}");
        assert_eq!(codes(&v), ["global_file"], "{path}: {v}");
    }
}

#[test]
fn round3_manifest_controls_stay_in_the_answers_detail() {
    let (s, _) = rust_repo();
    write(
        &s.0,
        "crates/core/Cargo.toml",
        "[package]\nname = 'core-fx'\nversion = '0.0.0'\n[dependencies.bridge]\npath = \"/outside\\u001b[2J\\r\\nforged\\u009b\\u202e\"\n",
    );
    let base = commit(&s.0, "terminal control in manifest path");
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    commit(&s.0, "change core");
    // The answer keeps the original detail for its readers (the runner
    // prints it JSON-escaped).
    let (code, json) = affected(&s.0, &["--base", &base]);
    assert_eq!(code, 0, "{json}");
    assert_eq!(json["data"]["mode"], "full", "{json}");
    assert!(
        json["data"]["reasons"][0]["detail"]
            .as_str()
            .unwrap()
            .contains('\x1b')
    );
}

/// A shared crate and two dependent crates, each with a precise test scope.
fn rust_target_repo() -> (Scratch, String) {
    let (s, _) = rust_repo();
    write(&s.0, "crates/core/src/extra.rs", "// another module\n");
    write(
        &s.0,
        "crates/core/tests/behavior.rs",
        "#[test] fn works() {}\n",
    );
    write(&s.0, "crates/cli/tests/smoke.rs", "#[test] fn works() {}\n");
    let mut cfg: Value = serde_json::from_str(
        &fs::read_to_string(s.0.join(".mdkg/config.json")).expect("target fixture"),
    )
    .expect("target fixture");
    cfg["affected"] = serde_json::json!({"version": 1, "rules": [
        {"paths": ["crates/core/src/lib.rs"], "select": {"rust_targets": [
            {"package": "core-fx", "test": "behavior"},
            {"package": "cli-fx", "test": "smoke"},
            {"package": "checks-fx", "lib": true}
        ]}},
        {"paths": ["docs/**"], "select": {"rust_targets": [{"package": "cli-fx", "lib": true}]}}
    ]});
    write(&s.0, ".mdkg/config.json", &cfg.to_string());
    let base = commit(&s.0, "target rules");
    (s, base)
}

#[test]
fn rust_target_rules_narrow_all_covered_dependents_and_keep_the_package_fields() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, base) = rust_target_repo();
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    commit(&s.0, "core fix");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        v["data"]["selected"]["rust"],
        serde_json::json!(["checks-fx", "cli-fx", "core-fx"])
    );
    assert_eq!(
        v["data"]["paths"][0]["selects"],
        serde_json::json!(["rust:checks-fx", "rust:cli-fx", "rust:core-fx"])
    );
    assert_eq!(v["data"]["warnings"], serde_json::json!([]));
    let targets = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("target fixture");
    assert_eq!(targets.len(), 3);
    let args = serde_json::json!([
        "test",
        "-p",
        "checks-fx",
        "-p",
        "cli-fx",
        "-p",
        "core-fx",
        "--lib",
        "--test",
        "behavior",
        "--test",
        "smoke"
    ]);
    assert!(targets.iter().all(|t| t["cargo_args"] == args));
    assert_eq!(targets[0]["kind"], "lib");
    assert_eq!(targets[1]["name"], "smoke");
    assert_eq!(targets[2]["name"], "behavior");
}

#[test]
fn rust_target_rules_do_not_drop_uncovered_dependents() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let path = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_str(&fs::read_to_string(&path).expect("target fixture"))
        .expect("target fixture");
    cfg["affected"]["rules"][0]["select"]["rust_targets"] = serde_json::json!([
        {"package": "core-fx", "test": "behavior"}
    ]);
    fs::write(path, cfg.to_string()).expect("target fixture");
    let base = commit(&s.0, "only core mapped");
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    commit(&s.0, "core fix");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    let targets = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("target fixture");
    assert_eq!(targets.len(), 3, "{v}");
    let whole = serde_json::json!(["test", "-p", "checks-fx", "-p", "cli-fx", "-p", "core-fx"]);
    assert!(targets.iter().all(|t| t["cargo_args"] == whole));
    assert_eq!(targets[2]["kind"], "test");
    let warnings = v["data"]["warnings"].as_array().expect("target fixture");
    assert_eq!(warnings.len(), 2);
    assert!(
        warnings
            .iter()
            .all(|w| w["path"] == "crates/core/src/lib.rs")
    );
}

#[test]
fn rust_target_whole_crate_fallback_dominates_default_scopes_across_paths() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, base) = rust_target_repo();
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    write(&s.0, "crates/core/src/extra.rs", "// unmapped change\n");
    commit(&s.0, "mapped and unmapped fix");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    let targets = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("target fixture");
    assert_eq!(targets.len(), 3, "{v}");
    assert!(targets.iter().all(|t| t["kind"] == "package"));
    assert!(
        v["data"]["warnings"]
            .as_array()
            .expect("target fixture")
            .iter()
            .all(|w| w["path"] == "crates/core/src/extra.rs")
    );
}

#[test]
fn rust_target_rules_naming_a_missing_package_fail_closed() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let path = s.0.join(".mdkg/config.json");
    let cfg: Value = serde_json::from_str(&fs::read_to_string(&path).expect("target fixture"))
        .expect("target fixture");
    // Alone, and beside a target that resolves.
    for targets in [
        serde_json::json!([{"package":"missing", "lib":true}]),
        serde_json::json!([
            {"package":"core-fx", "test":"behavior"},
            {"package":"cli-fz", "test":"smoke"}
        ]),
    ] {
        let mut cfg = cfg.clone();
        cfg["affected"]["rules"][1]["select"]["rust_targets"] = targets;
        fs::write(&path, cfg.to_string()).expect("target fixture");
        let base = commit(&s.0, "stale package rule");
        write(&s.0, "docs/new.md", &format!("docs {base}\n"));
        commit(&s.0, "docs change");
        let (exit, v) = affected_targets(&s.0, &["--base", &base]);
        assert_ne!(exit, 0, "{v}");
        assert_eq!(v["ok"], false, "{v}");
        assert!(v.get("data").is_none(), "{v}");
        assert_eq!(v["diagnostics"][0]["code"], "config.invalid");
    }
}

/// The shared config can name a test target that an older head predates
/// (0.7.2: tests/read_only.rs, named before every head had it). Each
/// missing target is skipped with a warning; a rule with none left runs its
/// packages whole; a head that has the target uses it.
#[test]
fn rust_target_rules_skip_targets_an_older_head_lacks() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let path = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_str(&fs::read_to_string(&path).expect("target fixture"))
        .expect("target fixture");
    cfg["affected"]["rules"][0]["select"]["rust_targets"]
        .as_array_mut()
        .expect("target fixture")
        .push(serde_json::json!({"package": "cli-fx", "test": "read_only"}));
    cfg["affected"]["rules"][1]["select"]["rust_targets"] =
        serde_json::json!([{"package": "cli-fx", "test": "read_only"}]);
    fs::write(path, cfg.to_string()).expect("target fixture");
    let base = commit(&s.0, "rules name a newer target");
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    write(&s.0, "docs/new.md", "docs\n");
    let old_head = commit(&s.0, "core and docs change, before read_only exists");

    let (exit, v) = affected_targets(&s.0, &["--base", &base, "--head", &old_head]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    let targets = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("target fixture");
    let mut seen: Vec<(String, String, String)> = targets
        .iter()
        .map(|t| {
            (
                t["package"].as_str().expect("a package").to_string(),
                t["kind"].as_str().expect("a kind").to_string(),
                t["name"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    seen.sort();
    // rule 0 keeps its three real targets; rule 1 has none, so cli-fx runs
    // whole, which subsumes cli-fx's smoke scope.
    assert_eq!(
        seen,
        [
            ("checks-fx".into(), "lib".into(), String::new()),
            ("cli-fx".into(), "package".into(), String::new()),
            ("core-fx".into(), "test".into(), "behavior".into()),
        ],
        "{v}"
    );
    let warnings = v["data"]["warnings"].as_array().expect("target fixture");
    let about = |p: &str| {
        warnings
            .iter()
            .find(|w| w["path"] == p)
            .unwrap_or_else(|| panic!("no warning for {p}: {v}"))["detail"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let core = about("crates/core/src/lib.rs");
    assert!(
        core.contains("affected.rules[0] names Rust target cli-fx test read_only"),
        "{core}"
    );
    assert!(core.contains("other targets still run"), "{core}");
    let docs = about("docs/new.md");
    assert!(docs.contains("affected.rules[1]"), "{docs}");
    assert!(docs.contains("whole tests run"), "{docs}");
    assert!(
        warnings
            .iter()
            .all(|w| w["packages"] == serde_json::json!(["cli-fx"])),
        "{v}"
    );

    // The newer head has the target: no warning, and the scope is used.
    write(
        &s.0,
        "crates/cli/tests/read_only.rs",
        "#[test] fn works() {}\n",
    );
    let newer = commit(&s.0, "add read_only");
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 3 }\n");
    write(&s.0, "docs/new.md", "more docs\n");
    commit(&s.0, "core and docs change, with read_only");
    let (exit, v) = affected_targets(&s.0, &["--base", &newer]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(v["data"]["warnings"], serde_json::json!([]), "{v}");
    let targets = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("target fixture");
    assert!(
        targets
            .iter()
            .any(|t| t["package"] == "cli-fx" && t["name"] == "read_only"),
        "{v}"
    );
    assert!(targets.iter().all(|t| t["kind"] != "package"), "{v}");
}

/// An uncertain tree may reach a `.rs` file outside its root's folder: a
/// computed include in tests/deep/main.rs climbs to tests/support.
#[test]
fn an_uncertain_tree_may_reach_files_outside_its_folder() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    write(d, "crates/cli/tests/support/shared.rs", "pub fn s() {}\n");
    write(
        d,
        "crates/cli/tests/direct.rs",
        "#[path = \"support/shared.rs\"]\nmod shared;\n#[test] fn t() { shared::s() }\n",
    );
    write(
        d,
        "crates/cli/tests/deep/main.rs",
        "include!(concat!(\"../support/\", \"shared.rs\"));\n#[test] fn t() { s() }\n",
    );
    let base = commit(d, "a computed include");
    write(d, "crates/cli/tests/support/shared.rs", "pub fn s() { }\n");
    commit(d, "change shared");
    let (exit, v) = affected_targets(d, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        plan(&v),
        [
            scope("cli-fx", "test", "deep"),
            scope("cli-fx", "test", "direct")
        ],
        "{v}"
    );
}

/// `include!` reads code from a file of any name, and the includes inside
/// it are followed too.
#[test]
fn includes_inside_a_non_rs_included_file_are_followed() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    write(d, "crates/cli/tests/common/shared.rs", "pub fn s() {}\n");
    write(
        d,
        "crates/cli/tests/common/wrapper.inc",
        "include!(\"shared.rs\");\n",
    );
    write(
        d,
        "crates/cli/tests/wrap.rs",
        "include!(\"common/wrapper.inc\");\n#[test] fn t() { s() }\n",
    );
    write(
        d,
        "crates/cli/tests/direct.rs",
        "#[path = \"common/shared.rs\"]\nmod shared;\n#[test] fn t() { shared::s() }\n",
    );
    let base = commit(d, "a wrapped include");
    write(d, "crates/cli/tests/common/shared.rs", "pub fn s() { }\n");
    commit(d, "change shared");
    let (exit, v) = affected_targets(d, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        plan(&v),
        [
            scope("cli-fx", "test", "direct"),
            scope("cli-fx", "test", "wrap")
        ],
        "{v}"
    );
}

/// A `#[path]` spelled in another case opens the tracked file on a
/// case-insensitive volume. Module trees accept only exact tracked
/// spellings, so `b`'s tree is uncertain, which selects it on every host.
#[test]
fn a_path_in_another_case_still_selects_its_target() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    write(
        d,
        "crates/cli/tests/a.rs",
        "pub fn a() {}\n#[test] fn t() {}\n",
    );
    write(
        d,
        "crates/cli/tests/b.rs",
        "#[path = \"A.rs\"]\nmod a;\n#[test] fn t() { a::a() }\n",
    );
    let base = commit(d, "a path in another case");
    write(
        d,
        "crates/cli/tests/a.rs",
        "pub fn a() { }\n#[test] fn t() {}\n",
    );
    commit(d, "change a");
    let (exit, v) = affected_targets(d, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        plan(&v),
        [scope("cli-fx", "test", "a"), scope("cli-fx", "test", "b")],
        "{v}"
    );
}

/// Another Unicode form of a tracked name (NFD for a tracked NFC one)
/// opens on macOS; an include spelled for one host may not open on another.
/// Neither is an exact tracked spelling, so either tree is uncertain and
/// its test is selected wherever the plan is made.
#[test]
fn other_spellings_and_cfg_includes_still_select_their_targets() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    let nfc = "caf\u{e9}";
    let nfd = "cafe\u{301}";
    write(
        d,
        &format!("crates/cli/tests/common/{nfc}.rs"),
        "pub fn c() {}\n",
    );
    write(
        d,
        "crates/cli/tests/composed.rs",
        &format!("#[path = \"common/{nfc}.rs\"]\nmod c;\n#[test] fn t() {{ c::c() }}\n"),
    );
    write(
        d,
        "crates/cli/tests/decomposed.rs",
        &format!("#[path = \"common/{nfd}.rs\"]\nmod c;\n#[test] fn t() {{ c::c() }}\n"),
    );
    write(d, "crates/cli/tests/common/shared.rs", "pub fn s() {}\n");
    write(
        d,
        "crates/cli/tests/common/wrapper.inc",
        "include!(\"shared.rs\");\n",
    );
    write(
        d,
        "crates/cli/tests/wrap.rs",
        "#[cfg(target_os = \"macos\")]\ninclude!(\"common/WRAPPER.inc\");\n#[test] fn t() {}\n",
    );
    write(
        d,
        "crates/cli/tests/direct.rs",
        "#[path = \"common/shared.rs\"]\nmod shared;\n#[test] fn t() { shared::s() }\n",
    );
    let base = commit(d, "other spellings");
    let tracked = git(
        d,
        &[
            "-c",
            "core.quotepath=off",
            "ls-files",
            "crates/cli/tests/common",
        ],
    );
    assert!(
        tracked.contains(nfc) && !tracked.contains(nfd),
        "git keeps the NFC spelling: {tracked}"
    );

    write(
        d,
        &format!("crates/cli/tests/common/{nfc}.rs"),
        "pub fn c() { }\n",
    );
    let mid = commit(d, "change the helper");
    let (exit, v) = affected_targets(d, &["--base", &base, "--head", &mid]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    let p = plan(&v);
    for t in ["composed", "decomposed"] {
        assert!(p.contains(&scope("cli-fx", "test", t)), "{t}: {v}");
    }

    write(d, "crates/cli/tests/common/shared.rs", "pub fn s() { }\n");
    commit(d, "change shared");
    let (exit, v) = affected_targets(d, &["--base", &mid]);
    assert_eq!(exit, 0, "{v}");
    let p = plan(&v);
    for t in ["direct", "wrap"] {
        assert!(p.contains(&scope("cli-fx", "test", t)), "{t}: {v}");
    }
}

/// A non-`.rs` file another crate's test includes under another spelling:
/// that test's tree is uncertain, so its crate runs whole too. And a
/// `#[path]` file owns its own folder, as rustc reads it, so a `mod` in it
/// isn't satisfied by a same-named file in the folder named after it.
#[test]
fn other_spellings_of_includes_and_path_file_children_still_select() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    write(d, "crates/cli/tests/common/data.inc", "1\n");
    write(
        d,
        "crates/core/tests/behavior.rs",
        "const D: u8 = include!(\"../../cli/tests/common/DATA.inc\");\n#[test] fn works() {}\n",
    );
    write(
        d,
        "crates/cli/tests/wrap.rs",
        "#[path = \"common/setup.rs\"]\nmod setup;\n#[test] fn t() {}\n",
    );
    write(
        d,
        "crates/cli/tests/common/setup.rs",
        "#[cfg(target_os = \"macos\")]\nmod item;\n",
    );
    write(d, "crates/cli/tests/common/ITEM.rs", "pub fn i() {}\n");
    write(
        d,
        "crates/cli/tests/common/setup/item.rs",
        "pub fn other() {}\n",
    );
    write(
        d,
        "crates/cli/tests/direct.rs",
        "#[path = \"common/ITEM.rs\"]\nmod item;\n#[test] fn t() { item::i() }\n",
    );
    let base = commit(d, "other spellings");

    write(d, "crates/cli/tests/common/data.inc", "2\n");
    let mid = commit(d, "change the data");
    let (exit, v) = affected_targets(d, &["--base", &base, "--head", &mid]);
    assert_eq!(exit, 0, "{v}");
    assert!(plan(&v).contains(&scope("core-fx", "package", "")), "{v}");

    write(d, "crates/cli/tests/common/ITEM.rs", "pub fn i() { }\n");
    commit(d, "change the item");
    let (exit, v) = affected_targets(d, &["--base", &mid]);
    assert_eq!(exit, 0, "{v}");
    let p = plan(&v);
    for t in ["direct", "wrap"] {
        assert!(p.contains(&scope("cli-fx", "test", t)), "{t}: {v}");
    }
}

/// A warning's detail can carry text from a module tree, such as a file
/// name, kept as it is (the runner prints it JSON-escaped).
#[test]
fn warnings_keep_a_module_trees_text_in_the_detail() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    // The library includes a file that declares a module, so its tree is
    // uncertain, and the reason names the included file.
    write(
        d,
        "crates/core/src/lib.rs",
        "include!(\"x\u{1b}[31m.rs\");\npub fn f() -> u8 { 1 }\n",
    );
    write(d, "crates/core/src/x\u{1b}[31m.rs", "mod m;\n");
    write(d, "crates/core/src/x\u{1b}[31m/m.rs", "\n");
    let base = commit(d, "an uncertain library tree");
    write(d, "crates/core/src/extra.rs", "// changed\n");
    commit(d, "change extra");
    let (_, v) = affected_targets(d, &["--base", &base]);
    let w = warning_for(&v, "crates/core/src/extra.rs");
    assert!(w.contains("may reach it"), "{w}");
    assert!(w.contains('\u{1b}'), "{w:?}");
}

/// A missing target named by the rule for a rename's old path is reported
/// against that old path, not the destination that didn't trigger it.
#[test]
fn a_missing_target_from_a_renames_old_side_names_the_old_path() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let path = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_str(&fs::read_to_string(&path).expect("target fixture"))
        .expect("target fixture");
    cfg["affected"]["rules"][1]["select"]["rust_targets"]
        .as_array_mut()
        .expect("target fixture")
        .push(serde_json::json!({"package": "cli-fx", "test": "read_only"}));
    cfg["affected"]["rules"]
        .as_array_mut()
        .expect("target fixture")
        .push(
            serde_json::json!({"paths": ["notes/**"], "select": {"rust_targets": [
                {"package": "core-fx", "test": "behavior"}
            ]}}),
        );
    fs::write(path, cfg.to_string()).expect("target fixture");
    write(
        &s.0,
        "docs/old.md",
        "a long enough note to keep its rename\n",
    );
    let base = commit(&s.0, "rules name a newer target, and a note");
    fs::create_dir_all(s.0.join("notes")).expect("target fixture");
    fs::rename(s.0.join("docs/old.md"), s.0.join("notes/old.md")).expect("target fixture");
    commit(&s.0, "move the note");

    let (exit, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(v["data"]["paths"][0]["status"], "R", "{v}");
    let warnings = v["data"]["warnings"].as_array().expect("target fixture");
    assert_eq!(warnings.len(), 1, "{v}");
    assert_eq!(warnings[0]["path"], "docs/old.md", "{v}");
    assert!(
        warnings[0]["detail"]
            .as_str()
            .unwrap()
            .contains("affected.rules[1] names Rust target cli-fx test read_only"),
        "{v}"
    );
}

/// The scopes a selective plan runs, as (package, kind, name).
fn plan(v: &Value) -> Vec<(String, String, String)> {
    let mut seen: Vec<(String, String, String)> = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("a plan")
        .iter()
        .map(|t| {
            (
                t["package"].as_str().expect("a package").to_string(),
                t["kind"].as_str().expect("a kind").to_string(),
                t["name"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    seen.sort();
    seen
}

fn scope(package: &str, kind: &str, name: &str) -> (String, String, String) {
    (package.into(), kind.into(), name.into())
}

/// The one warning about `path`.
fn warning_for(v: &Value, path: &str) -> String {
    v["data"]["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .find(|w| w["path"] == path)
        .unwrap_or_else(|| panic!("no warning for {path}: {v}"))["detail"]
        .as_str()
        .expect("a detail")
        .to_string()
}

/// A rule's `rust_tests_containing` selects every default integration test
/// whose module tree holds one of its literals, in any crate: through the
/// test's own file or a helper it reaches. A test added later is selected
/// with no rule edit, and a path outside the rule selects none of them.
#[test]
fn rust_tests_containing_selects_the_tests_whose_sources_hold_a_literal() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(d.join(".mdkg/config.json")).unwrap()).unwrap();
    cfg["affected"]["rules"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!(
            {"paths": ["crates/core/src/lib.rs", "crates/core/src/extra.rs"], "select": {"rust_tests_containing": [
                "join(\"git\")", "uses the seam"
            ]}}
        ));
    write(d, ".mdkg/config.json", &cfg.to_string());
    write(
        d,
        "crates/cli/tests/shim.rs",
        "#[test] fn t() { let _ = std::path::Path::new(\"s\").join(\"git\"); }\n",
    );
    write(
        d,
        "crates/cli/tests/helpers/git_shim.rs",
        "pub fn shim() -> std::path::PathBuf { std::path::Path::new(\"s\").join(\"git\") }\n",
    );
    write(
        d,
        "crates/cli/tests/via_helper.rs",
        "#[path = \"helpers/git_shim.rs\"]\nmod git_shim;\n#[test] fn t() { git_shim::shim(); }\n",
    );
    write(
        d,
        "crates/core/tests/marked.rs",
        "// This test uses the seam.\n#[test] fn t() {}\n",
    );
    // Close to a literal, but not one.
    write(
        d,
        "crates/core/tests/near.rs",
        "#[test] fn t() { let _ = std::path::Path::new(\"s\").join(\"gitx\"); }\n",
    );
    commit(d, "tests holding the literals");

    let run = |path: &str, text: &str| -> Value {
        let base = git(d, &["rev-parse", "HEAD"]);
        write(d, path, text);
        let head = commit(d, &format!("change {path}"));
        let (exit, v) = affected_targets(d, &["--base", &base, "--head", &head]);
        assert_eq!(exit, 0, "{v}");
        assert_eq!(v["data"]["mode"], "selective", "{v}");
        v
    };
    let covered = [
        scope("checks-fx", "lib", ""),
        scope("cli-fx", "test", "shim"),
        scope("cli-fx", "test", "smoke"),
        scope("cli-fx", "test", "via_helper"),
        scope("core-fx", "test", "behavior"),
        scope("core-fx", "test", "marked"),
    ];
    let v = run("crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    assert_eq!(plan(&v), covered, "{v}");
    assert_eq!(v["data"]["warnings"], serde_json::json!([]), "{v}");

    // A test added later is selected with no rule edit.
    write(
        d,
        "crates/cli/tests/later.rs",
        "#[test] fn t() { let _ = std::path::Path::new(\"s\").join(\"git\"); }\n",
    );
    commit(d, "a later shim test");
    let v = run("crates/core/src/lib.rs", "pub fn f() -> u8 { 3 }\n");
    let mut with_later = covered.to_vec();
    with_later.push(scope("cli-fx", "test", "later"));
    with_later.sort();
    assert_eq!(plan(&v), with_later, "{v}");

    // A path outside the rule: only its own rule's target.
    let v = run("docs/notes.md", "notes\n");
    assert_eq!(plan(&v), [scope("cli-fx", "lib", "")], "{v}");

    // A source file only this rule names keeps its crate's whole-crate
    // fallback, with the warning: the contained tests test the seam, not
    // the file's own code.
    let v = run("crates/core/src/extra.rs", "// changed for the seam\n");
    // The whole crates replace the finer plan, the contained tests with it.
    assert_eq!(
        plan(&v),
        [
            scope("checks-fx", "package", ""),
            scope("cli-fx", "package", ""),
            scope("core-fx", "package", ""),
        ],
        "{v}"
    );
    let w = warning_for(&v, "crates/core/src/extra.rs");
    assert!(w.contains("whole-crate tests"), "{w}");
}

/// 0.7.2 (e-affected): a changed `.rs` file that only integration tests'
/// module trees reach selects those tests, read from the head's `mod`,
/// `#[path]` and `include!` lines, with no rule; across crates too, and
/// with no dependent crate. What can't be derived soundly keeps the
/// whole-crate fallback, and the warning says why.
#[test]
fn rust_test_files_select_the_tests_whose_module_trees_reach_them() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let d = &s.0;
    write(
        d,
        "crates/cli/tests/common/mod.rs",
        "pub mod temp;\npub fn h() {}\n",
    );
    write(d, "crates/cli/tests/common/temp.rs", "pub fn t() {}\n");
    write(
        d,
        "crates/cli/tests/uses.rs",
        "// mod commented_out;\nmod common;\n#[test] fn t() { common::h() }\n",
    );
    write(
        d,
        "crates/cli/tests/pathed.rs",
        "#[path = \"common/temp.rs\"]\nmod temp;\n#[test] fn t() { temp::t() }\n",
    );
    write(d, "crates/cli/tests/alone.rs", "#[test] fn t() {}\n");
    write(
        d,
        "crates/cli/tests/reads.rs",
        "const D: &str = include_str!(\"fixtures/data.json\");\n#[test] fn t() { assert!(!D.is_empty()) }\n",
    );
    write(d, "crates/cli/tests/fixtures/data.json", "{}\n");
    // Another crate's test reaching into cli's test folder.
    write(
        d,
        "crates/core/tests/behavior.rs",
        "#[path = \"../../cli/tests/common/temp.rs\"]\nmod cross;\n#[test] fn works() { cross::t() }\n",
    );
    commit(d, "test files");

    // Each change is planned against the commit before it.
    let run = |path: &str, text: Option<&str>| -> Value {
        let base = git(d, &["rev-parse", "HEAD"]);
        match text {
            Some(t) => write(d, path, t),
            None => {
                fs::remove_file(d.join(path)).expect("remove");
            }
        }
        let head = commit(d, &format!("change {path}"));
        let (exit, v) = affected_targets(d, &["--base", &base, "--head", &head]);
        assert_eq!(exit, 0, "{v}");
        assert_eq!(v["data"]["mode"], "selective", "{v}");
        v
    };

    // A test target's own root: that target only.
    let v = run("crates/cli/tests/alone.rs", Some("#[test] fn t2() {}\n"));
    assert_eq!(plan(&v), [scope("cli-fx", "test", "alone")], "{v}");
    assert_eq!(v["data"]["warnings"], serde_json::json!([]), "{v}");
    assert_eq!(v["data"]["selected"]["rust"], serde_json::json!(["cli-fx"]));

    // A shared helper: every test whose tree reaches it, in both crates,
    // through mod, a nested mod and #[path].
    let v = run("crates/cli/tests/common/temp.rs", Some("pub fn t() { }\n"));
    assert_eq!(
        plan(&v),
        [
            scope("cli-fx", "test", "pathed"),
            scope("cli-fx", "test", "uses"),
            scope("core-fx", "test", "behavior"),
        ],
        "{v}"
    );
    assert_eq!(v["data"]["warnings"], serde_json::json!([]), "{v}");
    let v = run(
        "crates/cli/tests/common/mod.rs",
        Some("pub mod temp;\npub fn h() { }\n"),
    );
    assert_eq!(plan(&v), [scope("cli-fx", "test", "uses")], "{v}");

    // Not a .rs file: whole crates (checks-fx dev-depends on cli-fx).
    let whole_cli = [
        scope("checks-fx", "package", ""),
        scope("cli-fx", "package", ""),
    ];
    let v = run("crates/cli/tests/fixtures/data.json", Some("{\"a\": 1}\n"));
    assert_eq!(plan(&v), whole_cli, "{v}");
    let w = warning_for(&v, "crates/cli/tests/fixtures/data.json");
    assert!(w.contains("isn't a .rs file"), "{w}");

    // A .rs file no tree reaches.
    let v = run(
        "crates/cli/tests/helpers/unused.rs",
        Some("pub fn u() {}\n"),
    );
    assert_eq!(plan(&v), whole_cli, "{v}");
    let w = warning_for(&v, "crates/cli/tests/helpers/unused.rs");
    assert!(w.contains("no target's module tree reaches it"), "{w}");

    // A library module: the library reaches it, so the crate and its
    // dependents run whole.
    write(
        d,
        "crates/core/src/lib.rs",
        "mod extra;\npub fn f() -> u8 { 1 }\n",
    );
    commit(d, "declare extra");
    let v = run("crates/core/src/extra.rs", Some("// changed\n"));
    assert_eq!(
        plan(&v),
        [
            scope("checks-fx", "package", ""),
            scope("cli-fx", "package", ""),
            scope("core-fx", "package", ""),
        ],
        "{v}"
    );
    let w = warning_for(&v, "crates/core/src/extra.rs");
    assert!(w.contains("core-fx's library reaches it"), "{w}");

    // A tree it can't read soundly may reach any .rs file.
    write(
        d,
        "crates/cli/tests/made.rs",
        "macro_rules! m { ($n:ident) => { mod $n; } }\n#[test] fn t() {}\n",
    );
    commit(d, "a macro-made module");
    let v = run("crates/cli/tests/alone.rs", Some("#[test] fn t3() {}\n"));
    assert_eq!(
        plan(&v),
        [
            scope("cli-fx", "test", "alone"),
            scope("cli-fx", "test", "made")
        ],
        "{v}"
    );

    // A deletion: whole crates.
    let v = run("crates/cli/tests/alone.rs", None);
    assert_eq!(plan(&v), whole_cli, "{v}");
    let w = warning_for(&v, "crates/cli/tests/alone.rs");
    assert!(w.contains("deleted"), "{w}");
}

#[test]
fn rust_target_malformed_config_is_rejected() {
    for target in [
        serde_json::json!({"package":"x", "lib":false}),
        serde_json::json!({"package":"x", "lib":true, "test":"a"}),
        serde_json::json!({"package":"x", "test":"a", "extra":1}),
        serde_json::json!({"package":"x"}),
    ] {
        let (s, _) = repo();
        let mut cfg: Value = serde_json::from_str(
            &fs::read_to_string(s.0.join(".mdkg/config.json")).expect("target fixture"),
        )
        .expect("target fixture");
        cfg["affected"] =
            serde_json::json!({"rules":[{"paths":["docs/**"],"select":{"rust_targets":[target]}}]});
        write(&s.0, ".mdkg/config.json", &cfg.to_string());
        let base = commit(&s.0, "bad rule");
        write(&s.0, "docs/new.md", "docs\n");
        commit(&s.0, "docs change");
        let (_, v) = affected_targets(&s.0, &["--base", &base]);
        assert_eq!(v["ok"], false, "{v}");
        assert_eq!(v["diagnostics"][0]["code"], "config.invalid");
    }
}

#[test]
fn rust_target_binary_unit_tests_are_available_for_cli_crates() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    write(&s.0, "crates/lone/src/main.rs", "fn main() {}\n");
    let path = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_str(&fs::read_to_string(&path).expect("target fixture"))
        .expect("target fixture");
    cfg["affected"]["rules"][1]["select"]["rust_targets"] = serde_json::json!([
        {"package":"lone-fx", "bin":"lone-fx"}
    ]);
    fs::write(path, cfg.to_string()).expect("target fixture");
    let base = commit(&s.0, "binary target rule");
    write(&s.0, "docs/new.md", "docs\n");
    commit(&s.0, "docs change");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        v["data"]["selected"]["rust_targets"][0]["cargo_args"],
        serde_json::json!(["test", "-p", "lone-fx", "--bin", "lone-fx"])
    );
}

#[test]
fn rust_target_empty_lists_with_suites_fail_closed() {
    let (s, _) = repo();
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(s.0.join(".mdkg/config.json")).expect("config"))
            .expect("config JSON");
    cfg["affected"] = serde_json::json!({"rules":[{"paths":["docs/**"],"select":{
        "rust_targets":[],"suites":["docs"]
    }}]});
    write(&s.0, ".mdkg/config.json", &cfg.to_string());
    let base = commit(&s.0, "empty target list");
    write(&s.0, "docs/new.md", "docs\n");
    commit(&s.0, "docs change");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "config.invalid");
}

#[test]
fn rust_target_full_run_drops_selective_fallback_warnings() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, base) = rust_repo();
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    write(&s.0, "Cargo.lock", "# global\n");
    commit(&s.0, "source and global change");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(v["data"]["warnings"], serde_json::json!([]));
}

#[test]
fn rust_target_addition_preserves_go_path_selection_order() {
    if !have("go") {
        eprintln!("skipped: go isn't on PATH");
        return;
    }
    let (s, _) = repo();
    write(&s.0, "go.mod", "module example.com/a\n\ngo 1.21\n");
    write(&s.0, "z/root.go", "package root\n");
    write(&s.0, "nested/go.mod", "module example.com/a/a\n\ngo 1.21\n");
    write(&s.0, "nested/a.go", "package a\n");
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(s.0.join(".mdkg/config.json")).expect("config"))
            .expect("config JSON");
    cfg["affected"] =
        serde_json::json!({"rules":[{"paths":["docs/**"],"select":{"go":["./..."]}}]});
    write(&s.0, ".mdkg/config.json", &cfg.to_string());
    let base = commit(&s.0, "two modules and rule");
    write(&s.0, "docs/new.md", "docs\n");
    commit(&s.0, "docs change");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(
        v["data"]["paths"][0]["selects"],
        serde_json::json!(["go:example.com/a/z", "go:example.com/a/a"])
    );
}

#[test]
fn rust_target_grouped_invocation_preserves_feature_unified_tests() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let core = s.0.join("crates/core/Cargo.toml");
    fs::write(
        &core,
        fs::read_to_string(&core).expect("manifest") + "\n[features]\nshared = []\n",
    )
    .expect("features");
    let cli = s.0.join("crates/cli/Cargo.toml");
    fs::write(
        &cli,
        fs::read_to_string(&cli).expect("manifest").replace(
            "path = \"../core\"",
            "path = \"../core\", features = [\"shared\"]",
        ),
    )
    .expect("dependency features");
    write(
        &s.0,
        "crates/core/src/lib.rs",
        "pub fn f() -> u8 { 1 }\n#[cfg(feature=\"shared\")] #[test] fn feature_unified_test_runs() {}\n",
    );
    let path = s.0.join(".mdkg/config.json");
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("JSON");
    cfg["affected"]["rules"][1]["select"]["rust_targets"] = serde_json::json!([
        {"package":"core-fx","lib":true}, {"package":"cli-fx","test":"smoke"}
    ]);
    fs::write(path, cfg.to_string()).expect("config");
    let base = commit(&s.0, "feature-unified fixture");
    write(&s.0, "docs/new.md", "docs\n");
    commit(&s.0, "docs change");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    let targets = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("targets");
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["cargo_args"], targets[1]["cargo_args"]);
    let args: Vec<_> = targets[0]["cargo_args"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|s| s.as_str().expect("arg"))
        .collect();
    let out = isolated(Command::new("cargo").current_dir(&s.0))
        .args(args)
        .arg("--offline")
        .args(["--", "--test-threads=4"])
        .env("CARGO_BUILD_JOBS", "4")
        .output()
        .expect("Cargo plan runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("feature_unified_test_runs ... ok"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

fn assert_opt_in_rule_refused(dir: &Path, base: &str) {
    let (exit, v) = affected_targets(dir, &["--base", base]);
    assert_ne!(exit, 0, "{v}");
    assert_eq!(v["ok"], false, "{v}");
    assert!(
        v.get("data").is_none(),
        "legacy consumers must not receive a runnable selection: {v}"
    );
    let diagnostic = &v["diagnostics"][0];
    assert_eq!(diagnostic["code"], "config.invalid", "{v}");
    assert!(
        diagnostic["message"]
            .as_str()
            .expect("message")
            .contains("unsupported opt-in Rust target")
    );
    assert!(
        diagnostic["hint"]
            .as_str()
            .expect("hint")
            .contains("Remove this rust_targets entry")
    );
}

#[test]
fn rust_target_opt_in_rules_are_refused_before_selective_full_and_no_change_decisions() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, _) = rust_target_repo();
    let manifest = s.0.join("crates/core/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest).expect("manifest")
            + "\n[[test]]\nname=\"behavior\"\npath=\"tests/behavior.rs\"\ntest=false\n",
    )
    .expect("manifest target");
    let base = commit(&s.0, "unsupported opt-in rule");
    // The invalid rule is refused even with no changes or no matching path.
    assert_opt_in_rule_refused(&s.0, &base);
    write(&s.0, "docs/new.md", "docs\n");
    commit(&s.0, "unrelated selective path");
    assert_opt_in_rule_refused(&s.0, &base);
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    commit(&s.0, "matching source path");
    assert_opt_in_rule_refused(&s.0, &base);
    write(&s.0, "Cargo.lock", "# full-run path\n");
    commit(&s.0, "global full-run path");
    assert_opt_in_rule_refused(&s.0, &base);
}

#[test]
fn rust_target_opt_in_library_and_binary_rules_are_refused() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    for (package, section, target) in [
        (
            "core",
            "\n[lib]\ntest=false\n",
            serde_json::json!({"package":"core-fx","lib":true}),
        ),
        (
            "lone",
            "\n[[bin]]\nname=\"lone-fx\"\npath=\"src/main.rs\"\ntest=false\n",
            serde_json::json!({"package":"lone-fx","bin":"lone-fx"}),
        ),
    ] {
        let (s, _) = rust_target_repo();
        write(&s.0, "crates/lone/src/main.rs", "fn main() {}\n");
        let manifest = s.0.join(format!("crates/{package}/Cargo.toml"));
        fs::write(
            &manifest,
            fs::read_to_string(&manifest).expect("manifest") + section,
        )
        .expect("manifest target");
        let config_path = s.0.join(".mdkg/config.json");
        let mut config: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).expect("config")).expect("JSON");
        config["affected"]["rules"][1]["select"]["rust_targets"] = serde_json::json!([target]);
        fs::write(config_path, config.to_string()).expect("config");
        let base = commit(&s.0, "unsupported unit target");
        write(&s.0, "docs/new.md", "docs\n");
        commit(&s.0, "docs change");
        assert_opt_in_rule_refused(&s.0, &base);
    }
}

#[test]
fn rust_target_feature_gated_rules_are_refused_even_with_default_features() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    for defaults in ["", "default=[\"gate\"]\n"] {
        let (s, _) = rust_target_repo();
        let manifest = s.0.join("crates/core/Cargo.toml");
        fs::write(&manifest, fs::read_to_string(&manifest).expect("manifest") +
            &format!("\n[features]\n{defaults}gate=[]\n[[test]]\nname=\"behavior\"\npath=\"tests/behavior.rs\"\nrequired-features=[\"gate\"]\n")).expect("feature-gated target");
        let base = commit(&s.0, "feature-gated target rule");
        assert_opt_in_rule_refused(&s.0, &base);
        write(&s.0, "Cargo.lock", "# full run\n");
        commit(&s.0, "global change");
        assert_opt_in_rule_refused(&s.0, &base);
    }
}

#[test]
fn rust_target_rules_fail_without_an_adapter_or_a_safe_snapshot() {
    for unsafe_snapshot in [false, true] {
        let (s, _) = rust_target_repo();
        if unsafe_snapshot {
            #[cfg(unix)]
            std::os::unix::fs::symlink("README.md", s.0.join("snapshot-link")).expect("link");
            #[cfg(not(unix))]
            continue;
        } else {
            git(&s.0, &["rm", "-rf", "crates", "Cargo.toml"]);
        }
        let base = commit(&s.0, "target rules cannot be verified");
        write(&s.0, "docs/new.md", "docs\n");
        commit(&s.0, "docs change");
        let (exit, v) = affected_targets(&s.0, &["--base", &base]);
        assert_ne!(exit, 0, "{v}");
        assert_eq!(v["ok"], false, "{v}");
        assert!(v.get("data").is_none(), "{v}");
        assert_eq!(v["diagnostics"][0]["code"], "config.invalid");
        assert!(
            v["diagnostics"][0]["hint"]
                .as_str()
                .expect("hint")
                .contains("offline cargo metadata")
        );
    }
}

#[cfg(unix)]
#[test]
fn rust_target_rules_fail_when_offline_metadata_cannot_run() {
    use std::os::unix::fs::PermissionsExt;
    let (s, base) = rust_target_repo();
    let tools = scratch();
    let fake = tools.0.join("cargo");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf 'metadata unavailable\\n' >&2\nexit 2\n",
    )
    .expect("stub");
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("executable");
    let path = std::env::join_paths(
        std::iter::once(tools.0.clone()).chain(std::env::split_paths(
            &std::env::var_os("PATH").expect("PATH"),
        )),
    )
    .expect("PATH");
    let (code, v) = affected_env(
        &s.0,
        &["--targets", "--base", &base],
        &[("PATH", path.as_os_str())],
        &[],
    );
    assert_ne!(code, 0, "{v}");
    assert_eq!(v["ok"], false, "{v}");
    assert!(v.get("data").is_none(), "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "config.invalid");
    assert!(
        v["diagnostics"][0]["message"]
            .as_str()
            .expect("message")
            .contains("metadata unavailable")
    );
}

#[test]
fn rust_target_mode_requires_local_revisions_even_without_rules() {
    for has_rules in [false, true] {
        let (s, base) = if has_rules {
            rust_target_repo()
        } else {
            repo()
        };
        for args in [
            vec!["--base", "missing-revision"],
            vec!["--base", base.as_str(), "--head", "missing-revision"],
        ] {
            let (legacy_exit, legacy) = affected(&s.0, &args);
            assert_eq!(legacy_exit, 0, "{legacy}");
            assert_eq!(legacy["data"]["mode"], "full");
            let (exit, strict) = affected_targets(&s.0, &args);
            assert_ne!(exit, 0, "{strict}");
            assert_eq!(strict["ok"], false);
            assert!(strict.get("data").is_none());
            assert_eq!(strict["diagnostics"][0]["code"], "io.git_failed");
            assert!(
                strict["diagnostics"][0]["hint"]
                    .as_str()
                    .expect("hint")
                    .contains("Fetch")
            );
        }
    }
}

/// Paths of one list in the decision, such as `paths` or `from_main`.
fn listed(v: &Value, field: &str) -> Vec<String> {
    v["data"][field]
        .as_array()
        .unwrap_or_else(|| panic!("{field}: {v}"))
        .iter()
        .map(|p| p["path"].as_str().expect("path").to_string())
        .collect()
}

fn selected_rust(v: &Value) -> Vec<String> {
    v["data"]["selected"]["rust"]
        .as_array()
        .expect("rust")
        .iter()
        .map(|c| c.as_str().expect("crate").to_string())
        .collect()
}

/// A lane branch with a handoff, while main changes a global file, a
/// manifest, a crate, renames one file and deletes another; then the lane
/// changes its own crate and merges main. Returns the repository, the
/// handoff commit and main's tip.
fn lane_merging_main() -> (Scratch, String, String) {
    let (s, _) = rust_repo();
    write(&s.0, ".tool-versions", "rust 1.0\n");
    write(&s.0, "notes/old.txt", "moved by main\n");
    write(&s.0, "notes/gone.txt", "deleted by main\n");
    commit(&s.0, "more files");
    git(&s.0, &["checkout", "-q", "-b", "lane"]);
    write(
        &s.0,
        "crates/cli/src/lib.rs",
        "pub fn g() -> u8 { core_fx::f() + 1 }\n",
    );
    let handoff = commit(&s.0, "lane: first handoff");
    git(&s.0, &["checkout", "-q", "main"]);
    write(&s.0, ".tool-versions", "rust 2.0\n");
    write(
        &s.0,
        "crates/lone/Cargo.toml",
        "[package]\nname = \"lone-fx\"\nversion = \"0.0.1\"\nedition = \"2021\"\n",
    );
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    git(&s.0, &["mv", "notes/old.txt", "notes/new.txt"]);
    git(&s.0, &["rm", "-q", "notes/gone.txt"]);
    let main = commit(&s.0, "main moves on");
    git(&s.0, &["checkout", "-q", "lane"]);
    write(&s.0, "crates/checks/src/lib.rs", "// lane\n");
    commit(&s.0, "lane: second change");
    git(&s.0, &["merge", "-q", "--no-edit", "main"]);
    (s, handoff, main)
}

#[test]
fn a_lane_merging_main_stays_selective_for_its_own_change() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, handoff, main) = lane_merging_main();
    let (exit, v) = affected(&s.0, &["--base", &handoff]);
    assert_eq!(exit, 0);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(listed(&v, "paths"), ["crates/checks/src/lib.rs"], "{v}");
    assert_eq!(
        listed(&v, "from_main"),
        [
            ".tool-versions",
            "crates/core/src/lib.rs",
            "crates/lone/Cargo.toml",
            "notes/gone.txt",
            "notes/new.txt"
        ],
        "{v}"
    );
    let rename = &v["data"]["from_main"][4];
    assert_eq!(rename["status"], "R", "{v}");
    assert_eq!(rename["old_path"], "notes/old.txt", "{v}");
    assert_eq!(v["data"]["from_main"][3]["status"], "D", "{v}");
    assert_eq!(selected_rust(&v), ["checks-fx"]);
    assert_eq!(v["data"]["main"]["rev"], "main");
    assert_eq!(v["data"]["main"]["sha"], main.as_str());
    assert_eq!(v["data"]["main"]["merge_bases"], serde_json::json!([main]));
    assert!(v["data"]["main"].get("detail").is_none(), "{v}");
}

#[test]
fn a_lane_change_to_a_global_file_main_also_changed_is_still_full() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, handoff, _) = lane_merging_main();
    write(&s.0, ".tool-versions", "rust 3.0\n");
    commit(&s.0, "lane: its own toolchain");
    let (_, v) = affected(&s.0, &["--base", &handoff]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(codes(&v), ["global_file"], "{v}");
    assert!(listed(&v, "paths").contains(&".tool-versions".to_string()));
    assert!(!listed(&v, "from_main").contains(&".tool-versions".to_string()));
    // A mode change is the lane's too, even with main's blob.
    let (s, handoff, _) = lane_merging_main();
    git(
        &s.0,
        &["update-index", "--chmod=+x", "crates/core/src/lib.rs"],
    );
    git(&s.0, &["commit", "-q", "-m", "lane: mode only"]);
    let (_, v) = affected(&s.0, &["--base", &handoff]);
    assert!(
        listed(&v, "paths").contains(&"crates/core/src/lib.rs".to_string()),
        "{v}"
    );
    assert_eq!(v["data"]["mode"], "selective", "{v}");
}

#[test]
fn a_conflict_resolution_is_the_lanes_unless_it_takes_mains_blob() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    for (resolution, lanes) in [("rust 9.0\n", true), ("rust 2.0\n", false)] {
        let (s, _) = rust_repo();
        write(&s.0, ".tool-versions", "rust 1.0\n");
        commit(&s.0, "toolchain");
        git(&s.0, &["checkout", "-q", "-b", "lane"]);
        write(&s.0, "crates/cli/src/lib.rs", "pub fn g() -> u8 { 0 }\n");
        let handoff = commit(&s.0, "lane: handoff");
        write(&s.0, ".tool-versions", "rust 1.5\n");
        commit(&s.0, "lane: toolchain");
        git(&s.0, &["checkout", "-q", "main"]);
        write(&s.0, ".tool-versions", "rust 2.0\n");
        commit(&s.0, "main: toolchain");
        git(&s.0, &["checkout", "-q", "lane"]);
        let merged = isolated(Command::new("git").arg("-C").arg(&s.0).args([
            "-c",
            "core.hooksPath=/dev/null",
            "merge",
            "-q",
            "--no-edit",
            "main",
        ]))
        .output()
        .expect("git runs");
        assert!(!merged.status.success(), "the merge conflicts");
        write(&s.0, ".tool-versions", resolution);
        git(&s.0, &["add", ".tool-versions"]);
        git(&s.0, &["commit", "-q", "--no-edit"]);
        let (_, v) = affected(&s.0, &["--base", &handoff]);
        let path = ".tool-versions".to_string();
        if lanes {
            assert_eq!(v["data"]["mode"], "full", "{v}");
            assert!(listed(&v, "paths").contains(&path), "{v}");
        } else {
            assert_eq!(v["data"]["mode"], "selective", "{v}");
            assert_eq!(listed(&v, "from_main"), [path], "{v}");
        }
    }
}

#[test]
fn with_no_main_ref_nothing_is_skipped() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, handoff, main) = lane_merging_main();
    git(&s.0, &["branch", "-q", "-m", "main", "trunk"]);
    let (_, v) = affected(&s.0, &["--base", &handoff]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(v["data"].get("main").is_none(), "{v}");
    assert_eq!(v["data"]["from_main"], serde_json::json!([]));
    assert_eq!(listed(&v, "paths").len(), 6, "{v}");
    assert!(codes(&v).contains(&"global_file".to_string()));

    // A configured mainRef that names nothing falls back to `main`, which
    // is gone too.
    git(&s.0, &["config", "mdkg.mainRef", "nosuch"]);
    let (_, unresolved) = affected(&s.0, &["--base", &handoff]);
    assert_eq!(unresolved["data"], v["data"]);

    // An explicit ref that names nothing is reported, and skips nothing.
    let (exit, given) = affected(&s.0, &["--base", &handoff, "--main", "nosuch"]);
    assert_eq!(exit, 0);
    assert_eq!(given["data"]["mode"], "full", "{given}");
    assert_eq!(given["data"]["main"]["rev"], "nosuch");
    assert!(given["data"]["main"].get("sha").is_none(), "{given}");
    assert!(
        given["data"]["main"]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("names no commit")),
        "{given}"
    );

    // mdkg.mainRef, or --main, naming the renamed branch restores it.
    git(&s.0, &["config", "mdkg.mainRef", "trunk"]);
    let (_, configured) = affected(&s.0, &["--base", &handoff]);
    assert_eq!(configured["data"]["mode"], "selective", "{configured}");
    assert_eq!(configured["data"]["main"]["rev"], "trunk");
    git(&s.0, &["config", "--unset", "mdkg.mainRef"]);
    let (_, flag) = affected(&s.0, &["--base", &handoff, "--main", &main]);
    assert_eq!(flag["data"]["mode"], "selective", "{flag}");
    assert_eq!(listed(&flag, "from_main").len(), 5, "{flag}");
}

#[test]
fn a_head_on_main_skips_nothing() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, handoff, main) = lane_merging_main();
    // Main's own range: every path is main's, and main must still test it.
    let (_, v) = affected(&s.0, &["--base", &format!("{main}~1"), "--head", &main]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(v["data"]["from_main"], serde_json::json!([]));
    assert!(
        v["data"]["main"]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("the head is on main")),
        "{v}"
    );
    // Once main has merged the lane, the lane's head is on main too.
    git(&s.0, &["checkout", "-q", "main"]);
    git(&s.0, &["merge", "-q", "--no-edit", "lane"]);
    git(&s.0, &["checkout", "-q", "lane"]);
    let (_, v) = affected(&s.0, &["--base", &handoff]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(v["data"]["from_main"], serde_json::json!([]));
}

/// A prose edit a target rule covers selects one test target of its
/// package, not the package; `rust:` keeps naming the package for older
/// consumers, beside the target plan (#11719).
#[test]
fn a_prose_edit_selects_one_target_beside_its_package() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, base) = rust_target_repo();
    write(&s.0, "docs/design.md", "prose only\n");
    commit(&s.0, "prose");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(selected_rust(&v), ["cli-fx"]);
    let targets = v["data"]["selected"]["rust_targets"]
        .as_array()
        .expect("a target plan");
    assert_eq!(targets.len(), 1, "{v}");
    assert_eq!(
        targets[0]["cargo_args"],
        serde_json::json!(["test", "-p", "cli-fx", "--lib"]),
        "{v}"
    );
}

/// The verified gate (`--targets`) skips main's paths only for an explicit
/// `--main` naming a branch or remote-tracking ref: no ambient setting can
/// shrink it (orchestrator, #12089).
#[test]
fn under_targets_only_an_explicit_branch_main_skips() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, handoff, main) = lane_merging_main();
    let (_, v) = affected_targets(&s.0, &["--base", &handoff]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(v["data"].get("main").is_none(), "{v}");
    assert_eq!(v["data"]["from_main"], serde_json::json!([]));

    // A branch at the lane's own earlier commit, named by the shared config.
    git(&s.0, &["branch", "tmp", &handoff]);
    git(&s.0, &["config", "mdkg.mainRef", "tmp"]);
    let (_, v) = affected_targets(&s.0, &["--base", &format!("{handoff}~1")]);
    assert_eq!(v["data"]["from_main"], serde_json::json!([]), "{v}");
    git(&s.0, &["config", "--unset", "mdkg.mainRef"]);

    for (given, skips) in [
        ("main", true),
        ("refs/heads/main", true),
        (main.as_str(), false),
        ("nosuch", false),
    ] {
        let (_, v) = affected_targets(&s.0, &["--base", &handoff, "--main", given]);
        assert_eq!(v["data"]["main"]["rev"], given, "{v}");
        if skips {
            assert_eq!(v["data"]["mode"], "selective", "{given}: {v}");
            assert_eq!(listed(&v, "from_main").len(), 5, "{given}: {v}");
        } else {
            assert_eq!(v["data"]["mode"], "full", "{given}: {v}");
            assert_eq!(v["data"]["from_main"], serde_json::json!([]), "{given}");
            assert!(v["data"]["main"]["detail"].is_string(), "{given}: {v}");
        }
    }
    git(&s.0, &["update-ref", "refs/remotes/origin/main", &main]);
    let (_, v) = affected_targets(&s.0, &["--base", &handoff, "--main", "origin/main"]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
}

/// The default main ref comes from `mdkg.mainRef` in the repository's own
/// config only, never `$MDKG_MAIN_REF` (as R33 settled for the protected
/// list).
#[test]
fn the_environment_never_names_main() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, handoff, _) = lane_merging_main();
    git(&s.0, &["branch", "-q", "-m", "main", "trunk"]);
    let (_, v) = affected_env(
        &s.0,
        &["--base", &handoff],
        &[("MDKG_MAIN_REF", OsStr::new("trunk"))],
        &[],
    );
    assert!(v["data"].get("main").is_none(), "{v}");
    assert_eq!(v["data"]["from_main"], serde_json::json!([]));
    git(&s.0, &["config", "mdkg.mainRef", "refs/heads/trunk"]);
    let (_, v) = affected(&s.0, &["--base", &handoff]);
    assert_eq!(v["data"]["main"]["rev"], "refs/heads/trunk", "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
}

/// Every tracked source file under `crates/*/src` has rules naming a test
/// target in its crate and in each crate that depends on it, so no change
/// to it falls back to whole-crate tests (orchestrator, 2026-10-31: a new
/// file with no rule sent lanes to whole-package runs). Runs this
/// repository's own `affected` rules on a copy of its workspace, with every
/// such file changed.
#[test]
fn every_workspace_source_file_has_test_target_rules() {
    let Some((s, sources)) = workspace_copy() else {
        return;
    };
    let base = commit(&s.0, "the workspace and its rules");
    for path in &sources {
        let mut text = fs::read(s.0.join(path)).unwrap();
        text.extend_from_slice(b"\n// changed\n");
        fs::write(s.0.join(path), text).unwrap();
    }
    commit(&s.0, "every source file changed");
    let (_, v) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(v["ok"], true, "{v}");
    let mut problems: Vec<String> = v["data"]["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .map(|w| format!("{}: whole-crate tests for {}", w["path"], w["packages"]))
        .collect();
    problems.extend(
        v["data"]["reasons"]
            .as_array()
            .expect("reasons")
            .iter()
            .map(|r| format!("{}: {} ({})", r["path"], r["code"], r["detail"])),
    );
    assert!(
        problems.is_empty(),
        "{} source files lack test-target rules; add rules to .mdkg/config.json's \
         `affected` section naming a test target in each listed package:\n{}",
        problems.len(),
        problems.join("\n")
    );
    assert_eq!(v["data"]["mode"], "selective", "{v}");
}

/// A copy of this repository's workspace (its manifests and crates) in a
/// fixture repository using this repository's own `affected` rules, with
/// the tracked `.rs` files under `crates/*/src`. `None`, with the reason
/// printed, when cargo or the repository isn't here.
fn workspace_copy() -> Option<(Scratch, Vec<String>)> {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return None;
    }
    let top = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("affected fixture");
    if !top.join(".git").exists() || !top.join(".mdkg/config.json").is_file() {
        eprintln!("skipped: not run from the mdkg repository");
        return None;
    }
    let config: Value =
        serde_json::from_slice(&fs::read(top.join(".mdkg/config.json")).expect("affected fixture"))
            .expect("affected fixture");
    // The public export's graph is a fresh `mdkg init`, with no rules of
    // its own to check.
    if config.get("affected").is_none() {
        eprintln!("skipped: this repository's .mdkg/config.json has no `affected` rules");
        return None;
    }
    let tracked = git(
        &top,
        &[
            "ls-files",
            "-z",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "crates",
        ],
    );
    let (s, _) = repo();
    let mut sources = Vec::new();
    for path in tracked.split('\0').filter(|p| !p.is_empty()) {
        let from = top.join(path);
        // A file deleted in the checkout but not yet in the index.
        if !from.is_file() {
            continue;
        }
        let to = s.0.join(path);
        fs::create_dir_all(to.parent().expect("affected fixture")).expect("affected fixture");
        fs::copy(&from, &to).expect("affected fixture");
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() > 3 && parts[0] == "crates" && parts[2] == "src" && path.ends_with(".rs") {
            sources.push(path.to_string());
        }
    }
    assert!(!sources.is_empty(), "no source files under crates/*/src");
    let fixture = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&fixture).expect("affected fixture"))
        .expect("affected fixture");
    cfg["affected"] = config["affected"].clone();
    fs::write(&fixture, cfg.to_string()).expect("affected fixture");
    Some((s, sources))
}

/// A change to the git seam selects every test that puts a git shim on
/// PATH, or says it depends on the git mdkg starts, in any crate: these
/// tests failed only in a wave once, when the seam moved to an in-process
/// library (2026-11-12).
#[test]
fn a_git_seam_change_selects_every_test_that_shims_git() {
    let Some((s, _)) = workspace_copy() else {
        return;
    };
    commit(&s.0, "the workspace and its rules");
    // The git crate itself, and a caller that reaches git only through
    // its wrappers, each changed alone.
    for (path, contents) in [
        ("crates/mdkg-git/src/lib.rs", None),
        ("crates/mdkg-coord-sqlite/src/git.rs", None),
        ("crates/mdkg-graph/src/sync.rs", None),
        ("crates/mdkg-cli/src/serve_cli/git_serve.rs", None),
        ("crates/mdkg-api/src/record/create.rs", None),
        ("crates/mdkg-run/src/agents/status.rs", None),
        (
            "crates/mdkg-format/src/unlisted_git_caller.rs",
            Some("use mdkg_git as git;\n"),
        ),
        (
            "crates/mdkg-format/src/configured_caller.rs",
            Some("let git_binary = settings.executable(); Command::new(&git_binary);\n"),
        ),
        (
            "crates/mdkg-format/src/unlisted_git_caller.rs",
            Some("pub fn no_process() {}\n"),
        ),
    ] {
        let base = git(&s.0, &["rev-parse", "HEAD"]);
        let file = s.0.join(path);
        if let Some(contents) = contents {
            fs::write(&file, contents).unwrap();
        }
        let mut text = fs::read(&file).unwrap();
        text.extend_from_slice(b"\n// changed\n");
        fs::write(&file, text).unwrap();
        commit(&s.0, &format!("{path} changed"));
        let (exit, v) = affected_targets(&s.0, &["--base", &base]);
        assert_eq!(exit, 0, "{v}");
        assert_eq!(v["data"]["mode"], "selective", "{path}: {v}");
        let plan = plan(&v);
        for (package, test) in [
            ("mdkg", "git_signals"),
            ("mdkg", "coordination"),
            ("mdkg", "hook"),
            ("mdkg", "serve"),
            ("mdkg", "git_spawns"),
            ("mdkg", "agents"),
            ("mdkg", "mcp"),
            ("mdkg-coord-sqlite", "one_worktree_check"),
            ("mdkg-graph", "committed"),
            ("mdkg-run", "turn"),
        ] {
            assert!(
                plan.contains(&scope(package, "test", test)),
                "{path}: {package} {test} isn't selected: {plan:?}"
            );
        }
    }

    // A type mention/import alone must keep the ordinary source selection.
    let path = "crates/mdkg-format/src/command_type.rs";
    fs::write(s.0.join(path), "pub fn ordinary() {}\n").unwrap();
    let base = commit(&s.0, "ordinary source control");
    fs::write(
        s.0.join(path),
        "use std::process::Command; fn configure(_: &mut Command) {}\n",
    )
    .unwrap();
    let typed = commit(&s.0, "mention the command type without a constructor");
    let (exit, type_selection) = affected_targets(&s.0, &["--base", &base, "--head", &typed]);
    assert_eq!(exit, 0, "{type_selection}");
    assert_eq!(
        type_selection["data"]["mode"], "selective",
        "{type_selection}"
    );
    fs::write(s.0.join(path), "pub fn another_ordinary() {}\n").unwrap();
    commit(&s.0, "ordinary source edit");
    let (exit, ordinary_selection) = affected_targets(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{ordinary_selection}");
    assert_eq!(
        ordinary_selection["data"]["mode"], "selective",
        "{ordinary_selection}"
    );
    assert_eq!(plan(&type_selection), plan(&ordinary_selection));
    assert!(
        !plan(&type_selection).contains(&scope("mdkg", "test", "hook")),
        "{type_selection}"
    );
}

/// The selection with the snapshot's places set by environment.
fn affected_in(dir: &Path, base: &str, env: &[(&str, &Path)], unset: &[&str]) -> Value {
    let set: Vec<(&str, &OsStr)> = env.iter().map(|(k, v)| (*k, v.as_os_str())).collect();
    affected_env(dir, &["--base", base], &set, unset).1
}

/// A read-only sandbox's temporary folder: the snapshot moves to the
/// user cache, then to `$CARGO_TARGET_DIR`, and says where; with no place
/// at all the run is full and names each one.
#[cfg(unix)]
#[test]
fn a_read_only_temp_folder_moves_the_snapshot_and_says_where() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, base) = rust_repo();
    write(&s.0, "crates/core/src/lib.rs", "pub fn f() -> u8 { 2 }\n");
    commit(&s.0, "change core");
    let places = scratch();
    // A file where the folder should be: nothing can be made in it, root
    // included, as nothing can in a read-only sandbox's.
    let locked = places.0.join("locked");
    fs::write(&locked, "a file, not a folder\n").unwrap();
    let cache = places.0.join("cache");
    let target = places.0.join("target");
    let want = ["checks-fx", "cli-fx", "core-fx"];
    let rust = |v: &Value| -> Vec<String> {
        v["data"]["selected"]["rust"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_string())
            .collect()
    };

    // Writable temp: no fallback, and nothing skipped.
    let v = affected_in(&s.0, &base, &[], &[]);
    assert_eq!(v["data"]["snapshot"]["place"], "temp", "{v}");
    assert_eq!(v["data"]["snapshot"]["skipped"], serde_json::json!([]));
    assert_eq!(rust(&v), want);

    // Temp refused: the user cache.
    let v = affected_in(
        &s.0,
        &base,
        &[("TMPDIR", &locked), ("XDG_CACHE_HOME", &cache)],
        &["CARGO_TARGET_DIR"],
    );
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(v["data"]["snapshot"]["place"], "user_cache", "{v}");
    assert_eq!(v["data"]["snapshot"]["skipped"][0]["place"], "temp");
    assert_eq!(rust(&v), want);
    // The snapshot itself went away; its parent stays for the next run.
    assert_eq!(
        fs::read_dir(cache.join("mdkg/affected")).unwrap().count(),
        0
    );

    // Temp and cache refused: the reviewer's build folder.
    let v = affected_in(
        &s.0,
        &base,
        &[
            ("TMPDIR", &locked),
            ("XDG_CACHE_HOME", &locked),
            ("CARGO_TARGET_DIR", &target),
        ],
        &[],
    );
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(v["data"]["snapshot"]["place"], "cargo_target_dir", "{v}");
    assert_eq!(rust(&v), want);
    assert!(target.join("mdkg-affected").is_dir());

    // Nowhere: full, never silently.
    let v = affected_in(
        &s.0,
        &base,
        &[("TMPDIR", &locked), ("XDG_CACHE_HOME", &locked)],
        &["CARGO_TARGET_DIR"],
    );
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(v["data"]["snapshot"]["place"], Value::Null, "{v}");
    assert_eq!(
        v["data"]["snapshot"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["place"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["temp", "user_cache", "cargo_target_dir"]
    );
    let failed = v["data"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["code"] == "adapter_failed")
        .expect("adapter_failed");
    let detail = failed["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("no folder could hold the head's snapshot"),
        "{detail}"
    );
    assert_eq!(v["data"]["snapshot"]["error"], detail);

    // Under --targets the failure names every place too.
    let (_, v) = affected_env(
        &s.0,
        &["--base", &base, "--targets"],
        &[
            ("TMPDIR", locked.as_os_str()),
            ("XDG_CACHE_HOME", locked.as_os_str()),
        ],
        &["CARGO_TARGET_DIR"],
    );
    assert_eq!(v["ok"], false, "{v}");
    let message = v["diagnostics"].to_string();
    assert!(
        message.contains("the committed snapshot could not be created: no folder could hold"),
        "{message}"
    );
    assert!(
        message.contains("the user cache: can't create"),
        "{message}"
    );
}

/// A head the snapshot refuses before trying any place: no place, nothing
/// skipped, and the error says why.
#[cfg(unix)]
#[test]
fn a_refused_tree_says_why_without_blaming_a_place() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let (s, base) = rust_repo();
    std::os::unix::fs::symlink("lib.rs", s.0.join("crates/core/src/alias.rs")).unwrap();
    commit(&s.0, "a symlink");
    let v = affected_in(&s.0, &base, &[], &[]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(v["data"]["snapshot"]["place"], Value::Null, "{v}");
    assert_eq!(v["data"]["snapshot"]["skipped"], serde_json::json!([]));
    let error = v["data"]["snapshot"]["error"].as_str().expect("error");
    assert!(error.contains("symlink"), "{error}");
}

/// Every Rust target this repository's own `affected` rules name exists in
/// its workspace. `affected` skips a target the planned head lacks (an
/// older head than the shared config), so a stale name in the rules, left
/// after a test is renamed, would otherwise only warn and drop that test.
#[test]
fn every_rule_target_of_this_repository_exists_at_its_head() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let top = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    if !top.join(".git").exists() || !top.join(".mdkg/config.json").is_file() {
        eprintln!("skipped: not run from the mdkg repository");
        return;
    }
    let config: Value =
        serde_json::from_slice(&fs::read(top.join(".mdkg/config.json")).unwrap()).unwrap();
    let Some(rules) = config["affected"]["rules"].as_array() else {
        eprintln!("skipped: this repository's .mdkg/config.json has no `affected` rules");
        return;
    };
    let out = Command::new("cargo")
        .current_dir(&top)
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .output()
        .expect("cargo metadata runs");
    assert!(
        out.status.success(),
        "cargo metadata: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut have_targets = std::collections::BTreeSet::new();
    for package in meta["packages"].as_array().unwrap() {
        let name = package["name"].as_str().unwrap();
        for target in package["targets"].as_array().unwrap() {
            for kind in target["kind"].as_array().unwrap() {
                let kind = match kind.as_str().unwrap() {
                    "test" => "test",
                    "bin" => "bin",
                    "lib" | "rlib" | "dylib" | "staticlib" | "cdylib" | "proc-macro" => "lib",
                    _ => continue,
                };
                let target = if kind == "lib" {
                    String::new()
                } else {
                    target["name"].as_str().unwrap().to_string()
                };
                have_targets.insert((name.to_string(), kind, target));
            }
        }
    }
    let mut missing = Vec::new();
    for (i, rule) in rules.iter().enumerate() {
        let Some(targets) = rule["select"]["rust_targets"].as_array() else {
            continue;
        };
        for t in targets {
            let package = t["package"].as_str().unwrap().to_string();
            let want = if let Some(test) = t["test"].as_str() {
                (package, "test", test.to_string())
            } else if let Some(bin) = t["bin"].as_str() {
                (package, "bin", bin.to_string())
            } else {
                assert_eq!(t["lib"], true, "affected.rules[{i}]: {t}");
                (package, "lib", String::new())
            };
            if !have_targets.contains(&want) {
                missing.push(format!("affected.rules[{i}]: {t}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "rule targets this workspace doesn't have; rename or remove them in \
         .mdkg/config.json's `affected` section:\n{}",
        missing.join("\n")
    );
}

/// The watch tests check every message and channel record `msg` emits
/// against the resource schemas in docs/api, so a change to the code that
/// emits those records, or to any of those schemas, selects them. A field
/// added to message records without its schema once reached main because
/// only the msg tests ran. The turn-output schema also selects the two
/// tests that read it. Runs this repository's own `affected` rules on a
/// copy of its workspace, one change at a time.
#[test]
fn record_output_and_api_schema_changes_select_the_watch_tests() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let top = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    if !top.join(".git").exists() || !top.join(".mdkg/config.json").is_file() {
        eprintln!("skipped: not run from the mdkg repository");
        return;
    }
    let config: Value =
        serde_json::from_slice(&fs::read(top.join(".mdkg/config.json")).unwrap()).unwrap();
    if config.get("affected").is_none() {
        eprintln!("skipped: this repository's .mdkg/config.json has no `affected` rules");
        return;
    }
    let tracked = git(
        &top,
        &[
            "ls-files",
            "-z",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "crates",
            "docs/api",
        ],
    );
    let (s, _) = repo();
    for path in tracked.split('\0').filter(|p| !p.is_empty()) {
        let from = top.join(path);
        // A file deleted in the checkout but not yet in the index.
        if !from.is_file() {
            continue;
        }
        let to = s.0.join(path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(&from, &to).unwrap();
    }
    let fixture = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    cfg["affected"] = config["affected"].clone();
    fs::write(&fixture, cfg.to_string()).unwrap();
    let mut base = commit(&s.0, "the workspace and its rules");

    let watch = ("test", "watch");
    let only_watch = [watch];
    let turn_output = [watch, ("test", "agents"), ("test", "turn_output")];
    let mut cases: Vec<(&str, &[(&str, &str)])> = vec![
        // Message and channel records, and `msg --json` output.
        ("crates/mdkg-cli/src/msg.rs", &only_watch),
        // The watch stream itself.
        ("crates/mdkg-cli/src/msg/watch.rs", &only_watch),
    ];
    // Every tracked resource schema, so narrowing the docs/api rule to a
    // few of them fails here.
    let schemas: Vec<&str> = tracked
        .split('\0')
        .filter(|p| p.starts_with("docs/api/") && p.ends_with(".json"))
        .collect();
    assert!(
        schemas.contains(&"docs/api/mdkg.api.message.v1.json")
            && schemas.contains(&"docs/api/mdkg.api.turn_output.v1.json"),
        "docs/api's schemas aren't tracked: {schemas:?}"
    );
    for path in schemas {
        if path == "docs/api/mdkg.api.turn_output.v1.json" {
            cases.push((path, &turn_output));
        } else {
            cases.push((path, &only_watch));
        }
    }
    for (path, want) in cases {
        let file = s.0.join(path);
        assert!(file.is_file(), "{path} isn't in this workspace");
        let mut text = fs::read(&file).unwrap();
        // Trailing whitespace keeps a JSON schema valid and Rust source
        // building; only the path matters to `affected`.
        text.extend_from_slice(b"\n");
        fs::write(&file, text).unwrap();
        let head = commit(&s.0, &format!("change {path}"));
        let (_, v) = affected_targets(&s.0, &["--base", &base]);
        assert_eq!(v["ok"], true, "{path}: {v}");
        assert_eq!(v["data"]["mode"], "selective", "{path}: {v}");
        let selected: Vec<(String, String)> = v["data"]["selected"]["rust_targets"]
            .as_array()
            .expect("rust_targets")
            .iter()
            .filter(|t| t["package"] == "mdkg")
            .map(|t| {
                (
                    t["kind"].as_str().unwrap().to_string(),
                    t["name"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        for (kind, name) in want.iter() {
            assert!(
                selected.iter().any(|(k, n)| k == kind && n == name),
                "a change to {path} doesn't select mdkg's {kind} {name}: \
                 add it to that path's rule in .mdkg/config.json's `affected` \
                 section; selected: {selected:?}"
            );
        }
        base = head;
    }
}

/// Supervisor changes must select the CLI integration tests that exercise
/// starting, stopping and resuming agents, as well as the runner's tests.
#[test]
fn supervisor_changes_select_the_agents_integration_tests() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let top = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    if !top.join(".git").exists() || !top.join(".mdkg/config.json").is_file() {
        eprintln!("skipped: not run from the mdkg repository");
        return;
    }
    let config: Value =
        serde_json::from_slice(&fs::read(top.join(".mdkg/config.json")).unwrap()).unwrap();
    if config.get("affected").is_none() {
        eprintln!("skipped: this repository's .mdkg/config.json has no `affected` rules");
        return;
    }
    let tracked = git(
        &top,
        &[
            "ls-files",
            "-z",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "crates",
        ],
    );
    let (s, _) = repo();
    let mut sources = Vec::new();
    for path in tracked.split('\0').filter(|p| !p.is_empty()) {
        let from = top.join(path);
        if !from.is_file() {
            continue;
        }
        let to = s.0.join(path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(from, to).unwrap();
        if path == "crates/mdkg-run/src/supervise.rs"
            || path.starts_with("crates/mdkg-run/src/supervise/")
        {
            sources.push(path);
        }
    }
    assert!(sources.contains(&"crates/mdkg-run/src/supervise.rs"));
    assert!(
        sources
            .iter()
            .any(|p| p.starts_with("crates/mdkg-run/src/supervise/"))
    );
    let fixture = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    cfg["affected"] = config["affected"].clone();
    fs::write(fixture, cfg.to_string()).unwrap();
    let mut base = commit(&s.0, "the workspace and its rules");
    for path in sources {
        let file = s.0.join(path);
        let mut text = fs::read(&file).unwrap();
        text.extend_from_slice(b"\n// changed\n");
        fs::write(file, text).unwrap();
        let head = commit(&s.0, &format!("change {path}"));
        let (exit, v) = affected_targets(&s.0, &["--base", &base]);
        assert_eq!(exit, 0, "{path}: {v}");
        assert_eq!(v["data"]["mode"], "selective", "{path}: {v}");
        let selected = plan(&v);
        assert!(
            selected.contains(&scope("mdkg", "test", "agents")),
            "a change to {path} doesn't select mdkg's agents test: {selected:?}"
        );
        assert!(
            selected.contains(&scope("mdkg-run", "lib", "")),
            "a change to {path} lost the runner's library tests: {selected:?}"
        );
        base = head;
    }
}

/// The graph-checkout freeze, repair and wait paths (the worktree install's
/// repair status, lock wait and identity records, the writers' freeze
/// gate, and the dispatch-level check in main.rs) must select mdkg's
/// graph_repair and graph_ref_launcher tests. A wave once lost a full check
/// to graph_repair tests that a change to these paths didn't select.
#[test]
fn graph_checkout_changes_select_the_graph_repair_and_launcher_tests() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let top = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    if !top.join(".git").exists() || !top.join(".mdkg/config.json").is_file() {
        eprintln!("skipped: not run from the mdkg repository");
        return;
    }
    let config: Value =
        serde_json::from_slice(&fs::read(top.join(".mdkg/config.json")).unwrap()).unwrap();
    if config.get("affected").is_none() {
        eprintln!("skipped: this repository's .mdkg/config.json has no `affected` rules");
        return;
    }
    let tracked = git(
        &top,
        &[
            "ls-files",
            "-z",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "crates",
        ],
    );
    let (s, _) = repo();
    for path in tracked.split('\0').filter(|p| !p.is_empty()) {
        let from = top.join(path);
        if !from.is_file() {
            continue;
        }
        let to = s.0.join(path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(from, to).unwrap();
    }
    let fixture = s.0.join(".mdkg/config.json");
    let mut cfg: Value = serde_json::from_slice(&fs::read(&fixture).unwrap()).unwrap();
    cfg["affected"] = config["affected"].clone();
    // The git seam's rule selects tests by their content, and today that
    // takes in these targets by chance. Drop it, so this checks the rule
    // that names these paths.
    cfg["affected"]["rules"]
        .as_array_mut()
        .expect("rules")
        .retain(|rule| rule["select"].get("rust_tests_containing").is_none());
    fs::write(fixture, cfg.to_string()).unwrap();
    let mut base = commit(&s.0, "the workspace and its rules");
    for path in [
        "crates/mdkg-session/src/install/worktree.rs",
        "crates/mdkg-cli/src/graph_repair.rs",
        "crates/mdkg-cli/src/main.rs",
    ] {
        let file = s.0.join(path);
        assert!(file.is_file(), "{path} isn't in this workspace");
        let mut text = fs::read(&file).unwrap();
        text.extend_from_slice(b"\n// changed\n");
        fs::write(file, text).unwrap();
        let head = commit(&s.0, &format!("change {path}"));
        let (exit, v) = affected_targets(&s.0, &["--base", &base]);
        assert_eq!(exit, 0, "{path}: {v}");
        assert_eq!(v["data"]["mode"], "selective", "{path}: {v}");
        let selected = plan(&v);
        // A whole-package selection of mdkg runs every one of its targets.
        let whole = selected
            .iter()
            .any(|(package, kind, _)| package == "mdkg" && kind == "package");
        for test in ["graph_repair", "graph_ref_launcher"] {
            assert!(
                whole || selected.contains(&scope("mdkg", "test", test)),
                "a change to {path} doesn't select mdkg's {test} test: add it \
                 to that path's rule in .mdkg/config.json's `affected` \
                 section; selected: {selected:?}"
            );
        }
        base = head;
    }
}

/// Sets the config's `affected` section (or another top-level key).
fn set_config(dir: &Path, key: &str, value: Value) {
    let path = dir.join(".mdkg/config.json");
    let mut config: Value =
        serde_json::from_slice(&fs::read(&path).expect("config")).expect("config JSON");
    config[key] = value;
    write(dir, ".mdkg/config.json", &config.to_string());
}

fn suites(v: &Value) -> Vec<String> {
    v["data"]["selected"]["suites"]
        .as_array()
        .expect("suites")
        .iter()
        .map(|s| s.as_str().expect("suite").to_string())
        .collect()
}

/// A config edit confined to its `affected` rules selects the config's own
/// rule plus every added, changed or removed rule's targets; anything else
/// that differs keeps the run full.
#[test]
fn a_rules_only_config_edit_selects_the_changed_rules_targets() {
    let rules = || {
        vec![
            serde_json::json!({"paths": [".mdkg/config.json"], "select": {"suites": ["affected"]}}),
            serde_json::json!({"paths": ["docs/**"], "select": {"suites": ["docs"]}}),
            serde_json::json!({"paths": ["a/**"], "select": {"suites": ["a"]}}),
        ]
    };
    let added = {
        let mut r = rules();
        r.push(serde_json::json!({"paths": ["c/**"], "select": {"suites": ["c"]}}));
        r
    };
    let removed = {
        let mut r = rules();
        r.remove(2);
        r
    };
    let changed = {
        let mut r = rules();
        r[1] = serde_json::json!({"paths": ["docs/**"], "select": {"suites": ["docs2"]}});
        r
    };
    let reordered = {
        let mut r = rules();
        r.swap(1, 2);
        r
    };
    for (what, head, want) in [
        ("added", added, vec!["affected", "c"]),
        ("removed", removed, vec!["a", "affected"]),
        ("changed", changed, vec!["affected", "docs", "docs2"]),
        ("reordered", reordered, vec!["affected"]),
    ] {
        let (s, _) = repo();
        set_config(
            &s.0,
            "affected",
            serde_json::json!({"version": 1, "rules": rules()}),
        );
        let base = commit(&s.0, "rules");
        set_config(
            &s.0,
            "affected",
            serde_json::json!({"version": 1, "rules": head}),
        );
        commit(&s.0, what);
        let (code, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(code, 0, "{what}: {v}");
        assert_eq!(v["data"]["mode"], "selective", "{what}: {v}");
        assert_eq!(suites(&v), want, "{what}: {v}");
        assert_eq!(
            v["data"]["paths"][0]["matched_by"],
            serde_json::json!(["rule"]),
            "{what}"
        );
    }
    // A key outside `affected`, or `affected.global`, keeps it global.
    for (what, key, value) in [
        ("outside", "root_required", serde_json::json!(true)),
        (
            "global",
            "affected",
            serde_json::json!({"version": 1, "global": ["x/**"], "rules": rules()}),
        ),
    ] {
        let (s, _) = repo();
        set_config(
            &s.0,
            "affected",
            serde_json::json!({"version": 1, "rules": rules()}),
        );
        let base = commit(&s.0, "rules");
        set_config(&s.0, key, value);
        commit(&s.0, what);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], "full", "{what}: {v}");
        assert!(
            codes(&v).contains(&"global_file".to_string()),
            "{what}: {v}"
        );
    }
    // A base whose section doesn't parse fails toward full.
    let (s, _) = repo();
    set_config(&s.0, "affected", serde_json::json!({"rulez": []}));
    let base = commit(&s.0, "broken");
    set_config(
        &s.0,
        "affected",
        serde_json::json!({"version": 1, "rules": rules()}),
    );
    commit(&s.0, "fixed");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert!(codes(&v).contains(&"global_file".to_string()), "{v}");
}

/// The range's own rules can't narrow it: each changed path must also be
/// accounted for by the base's rules, and the config itself needs a rule
/// at the base.
#[test]
fn a_rules_only_config_edit_cant_exempt_its_own_range() {
    let own =
        serde_json::json!({"paths": [".mdkg/config.json"], "select": {"suites": ["affected"]}});
    let (s, _) = repo();
    set_config(
        &s.0,
        "affected",
        serde_json::json!({"rules": [own.clone()]}),
    );
    let base = commit(&s.0, "own rule");
    write(&s.0, "scripts/x.sh", "x\n");
    set_config(
        &s.0,
        "affected",
        serde_json::json!({"rules": [own.clone(), {"paths": ["scripts/**"], "select": "none"}]}),
    );
    commit(&s.0, "exempt scripts");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    let reasons = v["data"]["reasons"].as_array().expect("reasons");
    assert!(
        reasons.iter().any(|r| r["code"] == "unmatched_path"
            && r["path"] == "scripts/x.sh"
            && r["detail"]
                .as_str()
                .expect("detail")
                .contains("the base's rules")),
        "{v}"
    );
    assert!(
        !reasons.iter().any(|r| r["path"] == ".mdkg/config.json"),
        "{v}"
    );

    // Without a rule for the config at the base, adding one is still full.
    let (s, base) = repo();
    set_config(&s.0, "affected", serde_json::json!({"rules": [own]}));
    commit(&s.0, "own rule");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    let reasons = v["data"]["reasons"].as_array().expect("reasons");
    assert!(
        reasons.iter().any(|r| r["code"] == "global_file"
            && r["path"] == ".mdkg/config.json"
            && r["detail"]
                .as_str()
                .expect("detail")
                .contains("the base's rules")),
        "{v}"
    );
}

/// The Rust workspace with a rule naming the manifests' version tests.
fn rust_repo_with_version_rule(lock: Option<&str>) -> (Scratch, String) {
    let (s, _) = rust_repo();
    set_config(
        &s.0,
        "affected",
        serde_json::json!({"rules": [{"paths": ["Cargo.toml", "Cargo.lock", "crates/*/Cargo.toml"], "select": {"suites": ["version"]}}]}),
    );
    if let Some(lock) = lock {
        write(&s.0, "Cargo.lock", lock);
    }
    let base = commit(&s.0, "version rule");
    (s, base)
}

fn fixture_lock(local: &str, registry: &str) -> String {
    format!(
        "version = 4\n\n[[package]]\nname = \"cli-fx\"\nversion = \"{local}\"\ndependencies = [\n \"core-fx {local}\",\n \"dep-fx\",\n]\n\n[[package]]\nname = \"core-fx\"\nversion = \"{local}\"\n\n[[package]]\nname = \"core-fx\"\nversion = \"9.0.0\"\nsource = \"registry+https://example.invalid/index\"\nchecksum = \"00\"\n\n[[package]]\nname = \"dep-fx\"\nversion = \"{registry}\"\nsource = \"registry+https://example.invalid/index\"\nchecksum = \"00\"\n"
    )
}

/// A manifest change confined to the workspace packages' versions selects
/// the rule naming the version tests; anything else stays global.
#[test]
fn a_version_only_manifest_change_selects_the_version_rule() {
    if !have("cargo") {
        eprintln!("skipped: cargo isn't on PATH");
        return;
    }
    let core = "[package]\nname = \"core-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n";
    let cli = "[package]\nname = \"cli-fx\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[dependencies]\ncore-fx = { path = \"../core\" }\n";
    let bump = |text: &str| text.replace("0.0.0", "0.1.0");
    for (what, edits, want) in [
        (
            "version bump",
            vec![
                ("crates/core/Cargo.toml", bump(core)),
                (
                    "crates/cli/Cargo.toml",
                    bump(cli).replace(
                        "{ path = \"../core\" }",
                        "{ path = \"../core\", version = \"0.1.0\" }",
                    ),
                ),
                ("Cargo.lock", fixture_lock("0.1.0", "1.0.0")),
            ],
            "selective",
        ),
        (
            "a dependency change",
            vec![(
                "crates/cli/Cargo.toml",
                cli.replace(
                    "{ path = \"../core\" }",
                    "{ path = \"../core\", default-features = false }",
                ),
            )],
            "full",
        ),
        (
            "a lock change beyond the workspace versions",
            vec![("Cargo.lock", fixture_lock("0.1.0", "1.0.1"))],
            "full",
        ),
    ] {
        let (s, base) = rust_repo_with_version_rule(Some(&fixture_lock("0.0.0", "1.0.0")));
        for (path, text) in &edits {
            write(&s.0, path, text);
        }
        commit(&s.0, what);
        let (_, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(v["data"]["mode"], want, "{what}: {v}");
        if want == "selective" {
            assert_eq!(suites(&v), ["version"], "{what}: {v}");
            assert_eq!(
                v["data"]["selected"]["rust"],
                serde_json::json!([]),
                "{what}"
            );
        } else {
            assert!(
                codes(&v).contains(&"global_file".to_string()),
                "{what}: {v}"
            );
        }
    }
    // Without a rule naming the version tests, a bump stays global.
    let (s, base) = rust_repo();
    write(&s.0, "crates/core/Cargo.toml", &bump(core));
    commit(&s.0, "bump");
    let (_, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(codes(&v), ["global_file"], "{v}");
}

/// Content selectors use the selected commit, never the checkout or an
/// unrelated path containing the same literal; no language manifest is needed.
#[test]
fn content_path_rules_read_the_selected_head_and_respect_globs() {
    let (s, _) = repo();
    let cfg = s.0.join(".mdkg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
    config["affected"] = serde_json::json!({"rules": [
        {"paths": [{"glob": "src/**", "contains": ["git::", "new(&config.git)"]}], "select": {"suites": ["git-seam"]}},
        {"paths": ["**"], "select": "none"}
    ]});
    fs::write(&cfg, config.to_string()).unwrap();
    write(&s.0, "src/caller.rs", "ordinary source\n");
    write(&s.0, "docs/example.rs", "ordinary example\n");
    let base = commit(&s.0, "content rules");
    write(&s.0, "src/caller.rs", "Command::new(&config.git);\n");
    write(&s.0, "docs/example.rs", "git::read();\n");
    let head = commit(&s.0, "configured git caller");
    write(&s.0, "src/caller.rs", "ordinary source\n");
    let (exit, v) = affected(&s.0, &["--base", &base, "--head", &head]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(suites(&v), ["git-seam"], "{v}");
    assert_eq!(
        v["data"]["paths"][0]["selects"],
        serde_json::json!([]),
        "the docs glob must not match: {v}"
    );
    let plain = commit(&s.0, "remove the head's literal");
    write(&s.0, "src/caller.rs", "git::dirty_checkout_only();\n");
    let (_, v) = affected(&s.0, &["--base", &base, "--head", &plain]);
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert!(
        suites(&v).is_empty(),
        "dirty checkout supplied a literal: {v}"
    );
    let (_, v) = affected(&s.0, &["--base", &base, "--head", &head]);
    assert_eq!(
        suites(&v),
        ["git-seam"],
        "an older selected head lost its literal: {v}"
    );
}

/// A removed side has no file at the head. Its content rule still protects
/// the deletion or rename, including a file that was not Cargo-owned.
#[test]
fn content_path_rules_keep_deleted_and_renamed_sources() {
    for renamed in [false, true] {
        let (s, _) = repo();
        let cfg = s.0.join(".mdkg/config.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
        config["affected"] = serde_json::json!({"rules": [
            {"paths": [{"glob": "src/**", "contains": ["git::"]}], "select": {"suites": ["git-seam"]}},
            {"paths": ["**"], "select": "none"}
        ]});
        fs::write(&cfg, config.to_string()).unwrap();
        write(&s.0, "src/caller.txt", "git::read();\n");
        let base = commit(&s.0, "content rule source");
        if renamed {
            fs::rename(s.0.join("src/caller.txt"), s.0.join("moved.txt")).unwrap();
        } else {
            fs::remove_file(s.0.join("src/caller.txt")).unwrap();
        }
        commit(&s.0, "remove the source path");
        let (exit, v) = affected(&s.0, &["--base", &base]);
        assert_eq!(exit, 0, "{v}");
        assert_eq!(v["data"]["mode"], "selective", "{v}");
        assert_eq!(suites(&v), ["git-seam"], "{v}");
    }
}

/// Removing a content rule cannot narrow its own range: the base's rule
/// still checks head bytes, even when no manifest or head rule needs a tree.
#[test]
fn content_path_rules_keep_the_bases_selector_when_rules_change() {
    let (s, _) = repo();
    let cfg = s.0.join(".mdkg/config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
    config["affected"] = serde_json::json!({"rules": [
        {"paths": [{"glob": "src/**", "contains": ["git::"]}], "select": {"suites": ["git-seam"]}},
        {"paths": ["**"], "select": "none"}
    ]});
    fs::write(&cfg, config.to_string()).unwrap();
    write(&s.0, "src/caller.rs", "ordinary source\n");
    let base = commit(&s.0, "content rule at base");
    config["affected"]["rules"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    fs::write(&cfg, config.to_string()).unwrap();
    write(&s.0, "src/caller.rs", "git::read();\n");
    commit(&s.0, "remove content rule and add a caller");
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    let caller = v["data"]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["path"] == "src/caller.rs")
        .unwrap();
    assert_eq!(
        caller["selects"],
        serde_json::json!(["suite:git-seam"]),
        "{v}"
    );
}

/// Removing the last matching literal is still a seam change. After that
/// range, an ordinary edit to the non-caller no longer selects the seam.
#[test]
fn content_path_rules_keep_a_modified_source_that_stops_matching() {
    let (s, _) = repo();
    set_config(
        &s.0,
        "affected",
        serde_json::json!({"rules": [
            {"paths": [{"glob": "src/**", "contains": ["git::"]}], "select": {"suites": ["git-seam"]}},
            {"paths": ["**"], "select": "none"}
        ]}),
    );
    write(&s.0, "src/caller.rs", "git::read();\n");
    let base = commit(&s.0, "caller at the base");
    write(&s.0, "src/caller.rs", "ordinary source\n");
    let removed = commit(&s.0, "stop calling git");
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert_eq!(suites(&v), ["git-seam"], "{v}");
    write(&s.0, "src/caller.rs", "another ordinary source\n");
    commit(&s.0, "edit the former caller");
    let (exit, v) = affected(&s.0, &["--base", &removed]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "selective", "{v}");
    assert!(suites(&v).is_empty(), "{v}");
}

/// A base path that cannot supply regular-file bytes cannot silently
/// remove a content rule's targets, including in the verified target mode.
#[cfg(unix)]
#[test]
fn content_path_rules_fail_closed_when_the_base_is_not_readable() {
    let (s, _) = repo();
    set_config(
        &s.0,
        "affected",
        serde_json::json!({"rules": [
            {"paths": [{"glob": "src/**", "contains": ["git::"]}], "select": {"suites": ["git-seam"]}},
            {"paths": ["**"], "select": "none"}
        ]}),
    );
    fs::create_dir(s.0.join("src")).unwrap();
    std::os::unix::fs::symlink("absent.rs", s.0.join("src/caller.rs")).unwrap();
    let base = commit(&s.0, "a link at the base");
    fs::remove_file(s.0.join("src/caller.rs")).unwrap();
    write(&s.0, "src/caller.rs", "ordinary source\n");
    commit(&s.0, "replace the link with source");
    let (exit, v) = affected(&s.0, &["--base", &base]);
    assert_eq!(exit, 0, "{v}");
    assert_eq!(v["data"]["mode"], "full", "{v}");
    assert_eq!(codes(&v), ["adapter_failed"], "{v}");
    assert!(
        v["data"]["reasons"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("committed base path src/caller.rs isn't a regular file"),
        "{v}"
    );
    let (exit, v) = affected_targets(&s.0, &["--base", &base]);
    assert_ne!(exit, 0, "{v}");
    assert_eq!(v["ok"], false, "{v}");
    assert!(v.get("data").is_none(), "{v}");
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
