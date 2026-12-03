//! `graph commit` and `graph sync-checkout` on an installed checkout-mode
//! graph: a commit of exactly the named files under the graph writer's
//! lock, and main and the graph branch kept on one line of history,
//! through the CLI and MCP alike.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_mdkg");

struct Fixture {
    scratch: common::temp::Root,
    top: PathBuf,
    graph: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.scratch.cleanup();
    }
}

fn isolated(command: &mut Command, home: &Path) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    command
        .env_clear()
        .env("PATH", path)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
    common::without_launcher_env(command);
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    isolated(&mut command, dir);
    let out = command.arg("-C").arg(dir).args(args).output().expect("git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout)
        .expect("UTF-8")
        .trim()
        .to_owned()
}

/// `mdkg <args> --json` with `--root dir`: its envelope and exit code.
fn mdkg(dir: &Path, home: &Path, args: &[&str]) -> (Value, i32) {
    let mut command = Command::new(BIN);
    isolated(&mut command, home);
    let out = command
        .arg("--root")
        .arg(dir)
        .args(["--as", "fixture-writer"])
        .args(args)
        .arg("--json")
        .output()
        .expect("mdkg");
    let body: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stdout)));
    common::conforms_envelope(&body);
    (body, out.status.code().unwrap_or(-1))
}

fn ok(f: &Fixture, dir: &Path, args: &[&str]) -> Value {
    let (body, code) = mdkg(dir, &f.scratch, args);
    assert_eq!(body["ok"], true, "{args:?}: {body}");
    assert_eq!(code, 0);
    body["data"].clone()
}

fn refused(f: &Fixture, dir: &Path, args: &[&str], code: &str) -> Value {
    let (body, exit) = mdkg(dir, &f.scratch, args);
    assert_eq!(body["ok"], false, "{args:?}: {body}");
    assert_ne!(exit, 0);
    let codes: Vec<&str> = body["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(codes.contains(&code), "{args:?}: wanted {code}: {body}");
    body
}

/// A repository with an installed graph checkout, a committer identity
/// in its own config, and main checked out in the primary checkout.
fn fixture() -> Fixture {
    let top = common::temp::dir("mdkg-graph-commit");
    let top = top.canonical();
    let repo = top.join("repo");
    fs::create_dir_all(&repo).expect("repo");
    common::test_git::init(&repo, "main");
    git(&repo, &["config", "user.name", "Fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    let (body, code) = mdkg(&repo, &top, &["init"]);
    assert_eq!(code, 0, "{body}");
    fs::create_dir_all(repo.join("src")).expect("src");
    fs::write(repo.join("src/lib.rs"), "fn a() {}\n").expect("code");
    git(&repo, &["add", ".mdkg", "src"]);
    git(&repo, &["commit", "-qm", "fixture graph"]);
    let (body, code) = mdkg(&repo, &top, &["install"]);
    assert_eq!(code, 0, "{body}");
    let graph = repo.join(".worktrees/graph");
    assert!(graph.join(".mdkg").is_dir(), "a graph checkout");
    Fixture {
        scratch: top,
        top: repo,
        graph,
    }
}

fn head(dir: &Path, rev: &str) -> String {
    git(dir, &["rev-parse", rev])
}

#[test]
fn ears_graph_commit_checks_changed_tasks() {
    let f = fixture();
    let rel = ".mdkg/work/task.md";
    let content = "---\nid: task-0192f3a4-0000-7000-8000-000000000007\ntype: task\ntitle: Hand edit\nstatus: todo\ncreated: 2026-12-01\nupdated: 2026-12-01\n---\n";
    fs::create_dir_all(f.graph.join(".mdkg/work")).unwrap();
    fs::write(f.graph.join(rel), content).unwrap();
    let before = head(&f.graph, "HEAD");
    let args = ["graph", "commit", rel, "-m", "Hand edit"];
    refused(&f, &f.top, &args, "req.missing");
    assert_eq!(head(&f.graph, "HEAD"), before);
    fs::write(f.graph.join(rel), format!("{content}# Requirements\n- R1: The writer shall refuse invalid tasks.\n# Out of scope\nOther repositories.\n# Done when\nThe task can be committed.\n")).unwrap();
    ok(&f, &f.top, &args);
}

#[test]
fn a_graph_commit_commits_exactly_the_named_files() {
    let f = fixture();
    let g = &f.graph;
    let before = head(g, "HEAD");
    // A new node, an edited one, and changes nobody names.
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/hand.md"), "# By hand\n").expect("node");
    let config = g.join(".mdkg/config.json");
    let edited = format!(
        "{}\n",
        fs::read_to_string(&config).expect("config").trim_end()
    );
    fs::write(&config, format!("{edited}\n")).expect("edit");
    fs::write(g.join(".mdkg/work/untracked.md"), "left alone\n").expect("untracked");
    let data = ok(
        &f,
        &f.top,
        &[
            "graph",
            "commit",
            ".mdkg/work/hand.md",
            ".mdkg/config.json",
            "-m",
            "graph: hand edits",
        ],
    );
    let commit = data["commit"].as_str().expect("a commit").to_owned();
    assert_eq!(data["parent"], before.as_str());
    assert_eq!(data["branch"], "refs/heads/mdkg-sync");
    assert_eq!(head(g, "HEAD"), commit);
    assert_eq!(head(g, "HEAD^"), before);
    assert_eq!(
        git(g, &["show", "--format=%s", "--name-only", "HEAD"]),
        "graph: hand edits\n\n.mdkg/config.json\n.mdkg/work/hand.md"
    );
    assert_eq!(
        git(g, &["status", "--porcelain=v1", "--untracked-files=all"]),
        "?? .mdkg/work/untracked.md"
    );
    // Main didn't move: syncing is its own op.
    assert_eq!(head(&f.top, "main"), before);
    // Nothing left to commit.
    let again = ok(
        &f,
        &f.top,
        &[
            "graph",
            "commit",
            ".mdkg/work/hand.md",
            "-m",
            "graph: again",
        ],
    );
    assert_eq!(again["commit"], Value::Null);
    assert_eq!(head(g, "HEAD"), commit);
    // A deletion, named by its path, run from inside the graph checkout
    // while the deletion leaves it frozen for every other writer.
    fs::remove_file(g.join(".mdkg/work/hand.md")).expect("delete");
    let gone = ok(
        &f,
        g,
        &[
            "graph",
            "commit",
            ".mdkg/work/hand.md",
            "-m",
            "graph: drop hand",
        ],
    );
    assert!(gone["commit"].is_string());
    assert_eq!(
        git(g, &["show", "--format=", "--name-status", "HEAD"]),
        "D\t.mdkg/work/hand.md"
    );
}

#[test]
fn a_graph_commit_refuses_before_writing() {
    let f = fixture();
    let g = &f.graph;
    let before = head(g, "HEAD");
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    let refuse = |args: &[&str], code: &str| {
        refused(&f, &f.top, args, code);
        assert_eq!(head(g, "HEAD"), before, "{args:?}");
    };
    // Outside .mdkg/, a folder, `..`.
    refuse(
        &["graph", "commit", "src/lib.rs", "-m", "x"],
        "graph.write_invalid",
    );
    refuse(
        &["graph", "commit", ".mdkg/work", "-m", "x"],
        "graph.write_invalid",
    );
    refuse(
        &["graph", "commit", ".mdkg/../src/lib.rs", "-m", "x"],
        "graph.write_invalid",
    );
    refuse(
        &["graph", "commit", ".mdkg/work/a.md", "-m", " "],
        "usage.invalid_arguments",
    );
    // A tracked change the commit doesn't name: refused, named, and the
    // checkout left as it was.
    fs::write(g.join("src/lib.rs"), "fn b() {}\n").expect("code edit");
    let body = refused(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "x"],
        "graph.checkout_dirty",
    );
    assert!(body.to_string().contains("src/lib.rs"), "{body}");
    assert_eq!(head(g, "HEAD"), before);
    assert_eq!(
        git(g, &["status", "--porcelain=v1", "--untracked-files=all"]),
        "M src/lib.rs\n?? .mdkg/work/a.md"
    );
    git(g, &["checkout", "--", "src/lib.rs"]);
}

#[test]
fn a_credential_in_a_named_file_or_the_message_refuses_the_commit() {
    let f = fixture();
    let g = &f.graph;
    let before = head(g, "HEAD");
    let token = concat!("gh", "p_", "abcdefghijklmnopqrstuvwxyz0123456789");
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(
        g.join(".mdkg/work/s.md"),
        format!("# Notes\ntoken {token}\n"),
    )
    .expect("node");
    let body = refused(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/s.md", "-m", "graph: notes"],
        "graph.commit_secret",
    );
    assert!(
        !body.to_string().contains(token),
        "the match is never shown"
    );
    fs::write(g.join(".mdkg/work/s.md"), "# Notes\n").expect("clean node");
    let message = format!("graph: notes {token}");
    let body = refused(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/s.md", "-m", &message],
        "graph.commit_secret",
    );
    assert!(
        !body.to_string().contains(token),
        "the match is never shown"
    );
    assert_eq!(head(g, "HEAD"), before);
    assert_eq!(
        git(g, &["status", "--porcelain=v1", "--untracked-files=all"]),
        "?? .mdkg/work/s.md"
    );
}

#[test]
fn a_sync_main_s_checkout_can_t_take_refuses_before_merging() {
    let f = fixture();
    let g = &f.graph;
    // Diverged with disjoint changes, but main's checkout has an untracked
    // file where the graph side's new node goes.
    fs::write(f.top.join("src/lib.rs"), "fn e() {}\n").expect("code");
    git(&f.top, &["commit", "-qam", "code"]);
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/c.md"), "c\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/c.md", "-m", "graph: c"],
    );
    fs::create_dir_all(f.top.join(".mdkg/work")).expect("work");
    fs::write(f.top.join(".mdkg/work/c.md"), "in the way\n").expect("untracked");
    let (m, gh) = (head(&f.top, "main"), head(g, "HEAD"));
    let body = refused(
        &f,
        &f.top,
        &["graph", "sync-checkout"],
        "graph.checkout_blocked",
    );
    // The check names the first thing in the way: here the untracked
    // folder the file sits in (an untracked folder refuses even empty).
    assert!(body.to_string().contains(".mdkg/work"), "{body}");
    assert_eq!((head(&f.top, "main"), head(g, "HEAD")), (m, gh));
    assert_eq!(
        git(g, &["status", "--porcelain=v1", "--untracked-files=all"]),
        ""
    );
    // Moved aside, the same sync merges.
    fs::remove_dir_all(f.top.join(".mdkg/work")).expect("aside");
    let data = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(data["outcome"], "merged", "{data}");
}

#[test]
fn a_layout_the_in_process_commit_does_not_write_is_refused_never_committed_by_git() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/b.md"), "b\n").expect("other");
    let unchanged = |g: &Path| {
        (
            head(g, "HEAD"),
            git(g, &["ls-files", "-s"]),
            git(g, &["status", "--porcelain=v1", "--untracked-files=all"]),
        )
    };
    // An index of version 4, and a named file holding a carriage return:
    // each refused, typed, with nothing committed and no git started.
    git(g, &["update-index", "--index-version", "4"]);
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    let before = unchanged(g);
    refused(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
        "graph.commit_unsupported",
    );
    assert_eq!(unchanged(g), before);
    git(g, &["update-index", "--index-version", "2"]);
    fs::write(g.join(".mdkg/work/a.md"), "a\r\n").expect("node");
    let before = unchanged(g);
    refused(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
        "graph.commit_unsupported",
    );
    assert_eq!(unchanged(g), before);
    // On a case-sensitive disk, a missing named file never matches its
    // case variant outside .mdkg/.
    fs::write(g.join(".mdkg/work/Probe"), "").expect("probe");
    let case_sensitive = !g.join(".mdkg/work/probe").exists();
    fs::remove_file(g.join(".mdkg/work/Probe")).expect("probe");
    if case_sensitive {
        fs::create_dir_all(g.join(".MDKG/work")).expect("variant");
        fs::write(g.join(".MDKG/work/c.md"), "c\n").expect("variant");
        let before = head(g, "HEAD");
        refused(
            &f,
            &f.top,
            &["graph", "commit", ".mdkg/work/c.md", "-m", "graph: c"],
            "io.git_failed",
        );
        assert_eq!(head(g, "HEAD"), before);
        assert!(git(g, &["ls-files", "--", ".MDKG"]).is_empty());
    }
}

#[test]
fn a_name_spelled_in_another_case_than_the_disk_is_refused() {
    let f = fixture();
    let g = &f.graph;
    // git sets this at init on a case-insensitive disk; set here too, so
    // a case-sensitive disk runs the same check.
    git(g, &["config", "core.ignorecase", "true"]);
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
    );
    let before = head(g, "HEAD");
    fs::write(g.join(".mdkg/work/b.md"), "b\n").expect("new node");
    // A new file under a folder named in another case, and an unchanged
    // tracked file named in another case.
    for name in [".mdkg/Work/b.md", ".mdkg/WORK/a.md", ".mdkg/work/A.md"] {
        let body = refused(
            &f,
            &f.top,
            &["graph", "commit", name, "-m", "graph: case"],
            "graph.write_invalid",
        );
        assert!(body.to_string().contains("spelled .mdkg/work"), "{body}");
        assert_eq!(head(g, "HEAD"), before, "{name}");
    }
    assert!(
        !git(g, &["ls-files"]).contains("/Work/") && !git(g, &["ls-files"]).contains("/WORK/"),
        "no second spelling is tracked"
    );
    // Spelled as on disk, it commits.
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/b.md", "-m", "graph: b"],
    );
}

#[test]
fn the_checkouts_own_config_worktree_turns_the_case_check_on() {
    let f = fixture();
    let g = &f.graph;
    // The repository's config says false; only the graph checkout's own
    // config.worktree sets it.
    git(g, &["config", "core.ignorecase", "false"]);
    git(g, &["config", "extensions.worktreeConfig", "true"]);
    git(g, &["config", "--worktree", "core.ignorecase", "true"]);
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
    );
    let before = head(g, "HEAD");
    let body = refused(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/Work/a.md", "-m", "graph: case"],
        "graph.write_invalid",
    );
    assert!(body.to_string().contains("spelled .mdkg/work"), "{body}");
    assert_eq!(head(g, "HEAD"), before);
}

#[test]
fn a_folder_that_cant_be_listed_refuses_the_case_check() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture();
    let g = &f.graph;
    git(g, &["config", "core.ignorecase", "true"]);
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    let work = g.join(".mdkg/work");
    fs::set_permissions(&work, fs::Permissions::from_mode(0o311)).expect("execute only");
    // Root lists any folder: nothing to check there.
    let listable = fs::read_dir(&work).is_ok();
    let before = head(g, "HEAD");
    let refusal = (!listable).then(|| {
        refused(
            &f,
            &f.top,
            &["graph", "commit", ".mdkg/work/A.md", "-m", "graph: case"],
            "graph.write_invalid",
        )
    });
    fs::set_permissions(&work, fs::Permissions::from_mode(0o755)).expect("restore");
    if let Some(body) = refusal {
        assert!(body.to_string().contains("can't be checked"), "{body}");
        assert_eq!(head(g, "HEAD"), before);
        assert!(
            !git(g, &["ls-files"]).contains("work/A.md"),
            "no second spelling"
        );
    }
}

#[test]
fn both_ops_refuse_in_ref_mode() {
    let scratch = common::temp::dir("mdkg-graph-commit-ref").canonical();
    let repo = scratch.join("repo");
    fs::create_dir_all(&repo).expect("repo");
    common::test_git::init(&repo, "main");
    git(&repo, &["config", "user.name", "Fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    git(
        &repo,
        &["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"],
    );
    let (body, code) = mdkg(&repo, &scratch, &["init", "--work", "shared"]);
    assert_eq!(code, 0, "{body}");
    for args in [
        &["graph", "commit", ".mdkg/config.json", "-m", "x"][..],
        &["graph", "sync-checkout"],
    ] {
        let (body, code) = mdkg(&repo, &scratch, args);
        assert_ne!(code, 0, "{args:?}");
        assert_eq!(body["diagnostics"][0]["code"], "graph.ref_mode", "{body}");
    }
    scratch.cleanup();
}

#[test]
fn sync_checkout_fast_forwards_the_side_that_is_behind() {
    let f = fixture();
    let g = &f.graph;
    let start = head(&f.top, "main");
    let data = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(data["outcome"], "in_step", "{data}");
    // The graph ahead: main fast-forwards, its checkout's files too.
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    let made = ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
    );
    let data = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(data["outcome"], "main_forwarded", "{data}");
    assert_eq!(data["main_before"], start.as_str());
    assert_eq!(data["main"], made["commit"]);
    assert_eq!(head(&f.top, "main"), head(g, "HEAD"));
    assert!(f.top.join(".mdkg/work/a.md").is_file());
    // Main ahead: the graph checkout fast-forwards.
    fs::write(f.top.join("src/lib.rs"), "fn c() {}\n").expect("code");
    git(&f.top, &["commit", "-qam", "code"]);
    let data = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(data["outcome"], "graph_forwarded", "{data}");
    assert_eq!(head(g, "HEAD"), head(&f.top, "main"));
    assert_eq!(
        fs::read_to_string(g.join("src/lib.rs")).expect("synced"),
        "fn c() {}\n"
    );
}

#[test]
fn sync_checkout_merges_disjoint_changes_and_refuses_shared_ones() {
    let f = fixture();
    let g = &f.graph;
    // Code on main, a node on the graph branch: merged, then main
    // fast-forwarded to the merge.
    fs::write(f.top.join("src/lib.rs"), "fn d() {}\n").expect("code");
    git(&f.top, &["commit", "-qam", "code"]);
    let main_before = head(&f.top, "main");
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/b.md"), "b\n").expect("node");
    let made = ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/b.md", "-m", "graph: b"],
    );
    let graph_before = made["commit"].as_str().expect("commit").to_owned();
    let data = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(data["outcome"], "merged", "{data}");
    let merge = data["merge"].as_str().expect("merge").to_owned();
    assert_eq!(head(&f.top, "main"), merge);
    assert_eq!(head(g, "HEAD"), merge);
    assert_eq!(
        git(g, &["rev-list", "--parents", "-n", "1", &merge]),
        format!("{merge} {graph_before} {main_before}")
    );
    assert!(f.top.join(".mdkg/work/b.md").is_file());
    assert_eq!(
        fs::read_to_string(g.join("src/lib.rs")).expect("merged"),
        "fn d() {}\n"
    );
    // A file both sides changed: refused, both heads named, nothing moved.
    fs::write(f.top.join(".mdkg/work/b.md"), "on main\n").expect("main edit");
    git(&f.top, &["commit", "-qam", "main edits b"]);
    fs::write(g.join(".mdkg/work/b.md"), "on graph\n").expect("graph edit");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/b.md", "-m", "graph: b again"],
    );
    let (m, gh) = (head(&f.top, "main"), head(g, "HEAD"));
    let body = refused(
        &f,
        &f.top,
        &["graph", "sync-checkout"],
        "graph.checkout_diverged",
    );
    let text = body.to_string();
    assert!(
        text.contains(&m) && text.contains(&gh) && text.contains(".mdkg/work/b.md"),
        "{body}"
    );
    assert_eq!((head(&f.top, "main"), head(g, "HEAD")), (m, gh));
}

/// A commit on the graph branch, by git with no hooks, of a file outside
/// `.mdkg/`: what a stray write in the graph checkout would leave.
fn stray_commit(g: &Path, path: &str) -> String {
    let file = g.join(path);
    fs::create_dir_all(file.parent().expect("parent")).expect("folder");
    fs::write(&file, "stray\n").expect("stray");
    git(g, &["add", "--", path]);
    git(g, &["commit", "-q", "--no-verify", "-m", "stray"]);
    head(g, "HEAD")
}

#[test]
fn only_mdkg_sync_refuses_main_gaining_a_path_outside_mdkg_and_changes_nothing() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
    );
    stray_commit(g, "src/stray.rs");
    stray_commit(g, "README.md");
    let (m, gh) = (head(&f.top, "main"), head(g, "HEAD"));
    // Main would fast-forward: refused, the paths outside .mdkg/ named.
    let body = refused(
        &f,
        &f.top,
        &["graph", "sync-checkout", "--only-mdkg"],
        "graph.checkout_outside_mdkg",
    );
    let message = body["diagnostics"][0]["message"].as_str().expect("message");
    assert!(
        message.contains("src/stray.rs") && message.contains("README.md"),
        "{body}"
    );
    assert!(!message.contains(".mdkg/work/a.md"), "{body}");
    assert_eq!(
        (head(&f.top, "main"), head(g, "HEAD")),
        (m.clone(), gh.clone())
    );
    assert!(!f.top.join("src/stray.rs").exists());
    assert!(!f.top.join(".mdkg/work/a.md").exists());
    // Diverged, nothing on both sides: refused before the merge is made.
    fs::write(f.top.join("src/lib.rs"), "fn e() {}\n").expect("code");
    git(&f.top, &["commit", "-qam", "code"]);
    let m = head(&f.top, "main");
    refused(
        &f,
        &f.top,
        &["graph", "sync-checkout", "--only-mdkg"],
        "graph.checkout_outside_mdkg",
    );
    assert_eq!((head(&f.top, "main"), head(g, "HEAD")), (m, gh));
    assert_eq!(
        fs::read_to_string(g.join("src/lib.rs")).expect("graph's own"),
        "fn a() {}\n"
    );
    assert_eq!(git(g, &["status", "--porcelain=v1"]), "");
    // The guard is the caller's choice: without it the same sync merges.
    let data = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(data["outcome"], "merged", "{data}");
    assert!(f.top.join("src/stray.rs").is_file());
}

#[test]
fn only_mdkg_sync_moves_main_by_graph_files() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    let made = ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
    );
    let data = ok(&f, &f.top, &["graph", "sync-checkout", "--only-mdkg"]);
    assert_eq!(data["outcome"], "main_forwarded", "{data}");
    assert_eq!(data["main"], made["commit"]);
    // Main's own code isn't gained by main: the merge goes ahead.
    fs::write(f.top.join("src/lib.rs"), "fn f() {}\n").expect("code");
    git(&f.top, &["commit", "-qam", "code"]);
    fs::write(g.join(".mdkg/work/b.md"), "b\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/b.md", "-m", "graph: b"],
    );
    let data = ok(&f, &f.top, &["graph", "sync-checkout", "--only-mdkg"]);
    assert_eq!(data["outcome"], "merged", "{data}");
    assert_eq!(head(&f.top, "main"), head(g, "HEAD"));
    assert!(f.top.join(".mdkg/work/b.md").is_file());
    // The graph branch taking main's code is never refused.
    fs::write(f.top.join("src/lib.rs"), "fn h() {}\n").expect("code");
    git(&f.top, &["commit", "-qam", "more code"]);
    let data = ok(&f, &f.top, &["graph", "sync-checkout", "--only-mdkg"]);
    assert_eq!(data["outcome"], "graph_forwarded", "{data}");
}

/// The graph checkout's ORIG_HEAD file, as it stands (none: `None`).
fn orig_head(g: &Path) -> Option<String> {
    let path = PathBuf::from(git(g, &["rev-parse", "--git-path", "ORIG_HEAD"]));
    let path = if path.is_absolute() {
        path
    } else {
        g.join(path)
    };
    fs::read_to_string(path).ok()
}

/// The guard judges the merge git would make, computed before anything is
/// written: with directory renames on, git puts a graph file added under
/// a folder main moved out of `.mdkg/` where main moved it, a path the
/// graph side never named. Refused with both branches, the graph
/// checkout and its ORIG_HEAD untouched (review 1, F1).
#[test]
fn only_mdkg_sync_judges_the_merge_before_writing_it() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(g.join(".mdkg/notes")).expect("notes");
    fs::write(g.join(".mdkg/notes/x.md"), "x\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/notes/x.md", "-m", "graph: x"],
    );
    ok(&f, &f.top, &["graph", "sync-checkout"]);
    git(&f.top, &["config", "merge.directoryRenames", "true"]);
    fs::create_dir_all(f.top.join("docs")).expect("docs");
    git(&f.top, &["mv", ".mdkg/notes", "docs/notes"]);
    git(&f.top, &["commit", "-qm", "notes move to docs"]);
    fs::write(g.join(".mdkg/notes/y.md"), "y\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/notes/y.md", "-m", "graph: y"],
    );
    let (m, gh, orig) = (head(&f.top, "main"), head(g, "HEAD"), orig_head(g));
    let body = refused(
        &f,
        &f.top,
        &["graph", "sync-checkout", "--only-mdkg"],
        "graph.checkout_outside_mdkg",
    );
    let message = body["diagnostics"][0]["message"].as_str().expect("message");
    assert!(message.contains("docs/notes/y.md"), "{body}");
    assert!(!message.contains(".mdkg/notes/y.md"), "{body}");
    assert_eq!((head(&f.top, "main"), head(g, "HEAD")), (m, gh));
    assert_eq!(orig_head(g), orig);
    assert!(g.join(".mdkg/notes/y.md").is_file());
    assert!(!g.join("docs").exists());
    assert_eq!(git(g, &["status", "--porcelain=v1"]), "");
    // Unguarded, the same sync merges as git does.
    let data = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(data["outcome"], "merged", "{data}");
    assert!(f.top.join("docs/notes/y.md").is_file());
}

/// The other way round (review 1, F2): main moves a folder into `.mdkg/`
/// and the graph side adds a file under its old name, which the merge puts
/// under `.mdkg/`. Everything main gains is under `.mdkg/`, so it passes.
#[test]
fn only_mdkg_sync_passes_a_merge_that_moves_a_graph_side_file_into_mdkg() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(f.top.join("docs/notes")).expect("docs");
    fs::write(f.top.join("docs/notes/x.md"), "x\n").expect("doc");
    git(&f.top, &["add", "docs"]);
    git(&f.top, &["commit", "-qm", "docs"]);
    ok(&f, &f.top, &["graph", "sync-checkout"]);
    git(&f.top, &["config", "merge.directoryRenames", "true"]);
    git(&f.top, &["mv", "docs/notes", ".mdkg/notes"]);
    git(&f.top, &["commit", "-qm", "notes move into the graph"]);
    stray_commit(g, "docs/notes/y.md");
    let data = ok(&f, &f.top, &["graph", "sync-checkout", "--only-mdkg"]);
    assert_eq!(data["outcome"], "merged", "{data}");
    assert_eq!(head(&f.top, "main"), head(g, "HEAD"));
    assert!(f.top.join(".mdkg/notes/y.md").is_file());
    assert!(!f.top.join("docs/notes/y.md").exists());
}

/// A merge git can't make clean though no file changed on both sides (a
/// folder main moved, a file the graph side added under its old name, with
/// git's default `merge.directoryRenames=conflict`) refuses before
/// anything is written, naming the file.
#[test]
fn a_sync_whose_merge_isnt_clean_refuses_before_writing() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(g.join(".mdkg/notes")).expect("notes");
    fs::write(g.join(".mdkg/notes/x.md"), "x\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/notes/x.md", "-m", "graph: x"],
    );
    ok(&f, &f.top, &["graph", "sync-checkout"]);
    git(&f.top, &["mv", ".mdkg/notes", ".mdkg/kept"]);
    git(&f.top, &["commit", "-qm", "notes renamed"]);
    fs::write(g.join(".mdkg/notes/y.md"), "y\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/notes/y.md", "-m", "graph: y"],
    );
    let (m, gh, orig) = (head(&f.top, "main"), head(g, "HEAD"), orig_head(g));
    let body = refused(
        &f,
        &f.top,
        &["graph", "sync-checkout"],
        "graph.checkout_diverged",
    );
    assert!(body.to_string().contains("y.md"), "{body}");
    assert_eq!((head(&f.top, "main"), head(g, "HEAD")), (m, gh));
    assert_eq!(orig_head(g), orig);
    assert_eq!(git(g, &["status", "--porcelain=v1"]), "");
}

/// The guard reads what main would gain once the graph writer's lock is
/// held, not before: a stray commit made while the sync waits on the lock
/// is refused, though the branch held only graph files when it started.
#[test]
fn only_mdkg_sync_checks_under_the_lock_it_moves_main_under() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/a.md"), "a\n").expect("node");
    ok(
        &f,
        &f.top,
        &["graph", "commit", ".mdkg/work/a.md", "-m", "graph: a"],
    );
    let m = head(&f.top, "main");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(f.top.join(".git/mdkg/graph-worktree.lock"))
        .expect("lock");
    #[expect(
        clippy::disallowed_methods,
        reason = "simulates a graph worktree writer"
    )]
    lock.lock().expect("exclusive");
    let mut command = Command::new(BIN);
    isolated(&mut command, &f.scratch);
    let mut child = command
        .arg("--root")
        .arg(&f.top)
        .args(["--as", "fixture-writer"])
        .args(["graph", "sync-checkout", "--only-mdkg", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("mdkg");
    std::thread::sleep(std::time::Duration::from_millis(1_500));
    assert!(
        child.try_wait().expect("wait").is_none(),
        "the sync ran while another writer held the graph lock"
    );
    let gh = stray_commit(g, "src/late.rs");
    drop(lock);
    let out = child.wait_with_output().expect("wait");
    let body: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(body["ok"], false, "{body}");
    assert_eq!(
        body["diagnostics"][0]["code"], "graph.checkout_outside_mdkg",
        "{body}"
    );
    assert!(body.to_string().contains("src/late.rs"), "{body}");
    assert_eq!((head(&f.top, "main"), head(g, "HEAD")), (m, gh));
    assert!(!f.top.join("src/late.rs").exists());
}

#[test]
fn mcp_reaches_both_ops_as_the_cli_does_and_serve_routes_neither() {
    let f = fixture();
    let g = &f.graph;
    fs::create_dir_all(g.join(".mdkg/work")).expect("work");
    fs::write(g.join(".mdkg/work/m.md"), "m\n").expect("node");
    let mut command = Command::new(BIN);
    isolated(&mut command, &f.scratch);
    let mut child = command
        .arg("--root")
        .arg(&f.top)
        .args(["--as", "fixture-writer", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("mcp");
    let mut stdin = child.stdin.take().expect("stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
    let mut request = |id: u64, method: &str, params: Value| -> Value {
        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
        )
        .expect("write");
        stdin.flush().expect("flush");
        let line = lines.next().expect("a reply").expect("line");
        serde_json::from_str(&line).expect("JSON")
    };
    request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        }),
    );
    let envelope = |reply: &Value| -> Value {
        let text = reply["result"]["content"]
            .as_array()
            .and_then(|c| c.last())
            .and_then(|c| c["text"].as_str())
            .expect("text");
        serde_json::from_str(text).expect("envelope")
    };
    let committed = envelope(&request(
        2,
        "tools/call",
        json!({ "name": "graph_commit", "arguments": {
            "paths": [".mdkg/work/m.md"], "message": "graph: m" } }),
    ));
    assert_eq!(committed["ok"], true, "{committed}");
    assert_eq!(
        committed["data"]["commit"].as_str(),
        Some(head(g, "HEAD").as_str())
    );
    let synced = envelope(&request(
        3,
        "tools/call",
        json!({ "name": "graph_checkout_sync", "arguments": {} }),
    ));
    assert_eq!(synced["ok"], true, "{synced}");
    assert_eq!(synced["data"]["outcome"], "main_forwarded");
    // The CLI answers the same envelope's shape for the same state.
    let cli = ok(&f, &f.top, &["graph", "sync-checkout"]);
    assert_eq!(cli["outcome"], "in_step");
    assert_eq!(
        cli.as_object()
            .map(|o| o.keys().cloned().collect::<Vec<_>>()),
        synced["data"]
            .as_object()
            .map(|o| o.keys().cloned().collect::<Vec<_>>())
    );
    drop(stdin);
    child.kill().ok();
    child.wait().ok();
    // Host operations: no served route, so serve never reaches them.
    for name in ["graph.commit", "graph.checkout_sync"] {
        let op = mdkg_api::registry::OPS
            .iter()
            .find(|o| o.name == name)
            .expect(name);
        assert!(op.http.is_none(), "{name} is routed");
        assert_eq!(op.class, mdkg_ops::Class::Host, "{name}");
        assert!(op.handler.is_some(), "{name} runs in the kernel");
    }
}
