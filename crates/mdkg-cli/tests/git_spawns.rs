//! Each git check runs once per process (#53, task-45): the checked `Repo`
//! is kept for the process, so a command that opens it several times (as
//! `next` and `status` do) asks git once. A `git` on `PATH` that logs its
//! arguments counts them.

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Scratch(common::temp::Root);

/// This process's scratch folders, which [`isolated`] settles before each
/// mdkg run.
static SCRATCH: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

impl Scratch {
    fn new(path: common::temp::Root) -> Self {
        SCRATCH
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.clone());
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        SCRATCH
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|p| p != self.0.as_path());
        self.0.cleanup();
    }
}

/// Every mdkg run here waits, before it starts, until the git config files
/// in this process's scratch folders are past git's racy margin (see
/// `mdkg_git`'s `racy`). A config answer read within 50 ms of its file's
/// change isn't kept, so a fixture that wrote `.git/config` (or an include
/// target) just before a count would count a second read, by timing alone.
/// The cache checks ctime as well as mtime, and setting a file's times
/// back changes its ctime, so a fixture can't age the files: it waits, and
/// only as long as the newest of them needs. The hooks folder isn't
/// stamped, so nothing in it is waited for.
fn isolated(cmd: &mut Command) -> &mut Command {
    if cmd.get_program() == Path::new(env!("CARGO_BIN_EXE_mdkg")) {
        past_the_racy_margin();
    }
    common::without_launcher_env(cmd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
}

/// Waits until every file named like a git config (`config`,
/// `config.worktree`, `*.gitconfig`) in this process's scratch folders,
/// outside `.mdkg` and object stores, has an mtime and a ctime older than
/// the racy margin: 100 ms for a timestamp with nanoseconds (twice git's
/// 50 ms), past two whole seconds for a whole-second one.
fn past_the_racy_margin() {
    let roots = SCRATCH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mut until = UNIX_EPOCH;
    for root in &roots {
        settled_after(root, &mut until);
    }
    if let Ok(wait) = until.duration_since(SystemTime::now()) {
        std::thread::sleep(wait);
    }
}

fn settled_after(path: &Path, until: &mut SystemTime) {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    if meta.is_dir() {
        if matches!(name.as_deref(), Some(".mdkg" | "objects")) {
            return;
        }
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            settled_after(&entry.path(), until);
        }
    } else if meta.is_file() && name.is_some_and(|n| n.contains("config")) {
        for (secs, ns) in [
            (meta.mtime(), meta.mtime_nsec()),
            (meta.ctime(), meta.ctime_nsec()),
        ] {
            let at = UNIX_EPOCH + Duration::from_secs(u64::try_from(secs).unwrap_or(0));
            let past = if ns == 0 {
                at + Duration::from_millis(2_010)
            } else {
                at + Duration::from_nanos(u64::try_from(ns).unwrap_or(0))
                    + Duration::from_millis(100)
            };
            *until = (*until).max(past);
        }
    }
}

fn copy_tree(src: &Path, dest: &Path) {
    for entry in fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let target = dest.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            fs::create_dir_all(&target).expect("mkdir");
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

/// A committed graph in `<scratch>/repo`, and a logging `git` in
/// `<scratch>/shim`.
fn setup() -> Scratch {
    setup_in("sha1")
}

/// [`setup`] in a repository of the given object format.
fn setup_in(format: &str) -> Scratch {
    let dir = common::temp::dir("mdkg-cli-git-spawns");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).expect("repo");
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    common::template::copy(
        &format!("git-spawns-basic-{format}"),
        &[
            &conformance.join("base"),
            &conformance.join("cases/g01-valid-basic"),
        ],
        |repo| {
            let object_format = format!("--object-format={format}");
            copy_tree(&conformance.join("base"), repo);
            copy_tree(&conformance.join("cases/g01-valid-basic"), repo);
            fs::remove_file(repo.join("commands")).ok();
            common::test_git::init_with(repo, "main", &[object_format.as_str()]);
            for args in [&["add", "."][..], &["commit", "-q", "-m", "init"]] {
                fixture_git(repo, args);
            }
        },
        &repo,
    );
    let real = String::from_utf8(
        Command::new("/bin/sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("sh")
            .stdout,
    )
    .expect("utf-8");
    let shim = dir.join("shim");
    fs::create_dir_all(&shim).expect("shim");
    let git = shim.join("git");
    fs::write(
        &git,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SPAWN_LOG\"\nexec {} \"$@\"\n",
            real.trim()
        ),
    )
    .expect("shim");
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).expect("chmod");
    Scratch::new(dir.canonical())
}

/// The git calls one command makes.
fn calls(dir: &Path, args: &[&str]) -> Vec<String> {
    calls_with(dir, args, &[])
}

/// As [`calls`], with variables set (`Some`) or removed (`None`).
fn calls_with(dir: &Path, args: &[&str], vars: &[(&str, Option<&str>)]) -> Vec<String> {
    observed_with(dir, args, vars).0
}

fn observed_with(
    dir: &Path,
    args: &[&str],
    vars: &[(&str, Option<&str>)],
) -> (Vec<String>, serde_json::Value) {
    let log = dir.join("spawns.log");
    fs::write(&log, "").expect("log");
    let path = format!(
        "{}:{}",
        dir.join("shim").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut cmd)
        .arg("--root")
        .arg(dir.join("repo"))
        .args(args)
        .arg("--json")
        .env("PATH", path)
        .env("SPAWN_LOG", &log)
        // The user's own git config can't change what's counted.
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("XDG_DATA_HOME", dir.join(".local/share"))
        .env("CODEX_HOME", dir.join(".codex"));
    for (var, value) in vars {
        match value {
            Some(v) => cmd.env(var, v),
            None => cmd.env_remove(var),
        };
    }
    let out = cmd.output().expect("run mdkg");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)));
    assert_eq!(value["ok"], true, "{args:?}: {value}");
    (
        fs::read_to_string(&log)
            .expect("log")
            .lines()
            .map(String::from)
            .collect(),
        value,
    )
}

#[test]
fn every_worktree_check_runs_once_per_command() {
    let s = setup();
    // The checks `Repo::open` makes: the top, git's view of the folder,
    // and the hooks config defines.
    let checks = [
        "rev-parse --show-toplevel",
        "rev-parse --path-format=absolute --git-dir",
        "--get-regexp ^hook",
    ];
    for args in [
        &["--as", "agent-a", "list"][..],
        &["--as", "agent-a", "show", "task-1"],
        &["--as", "agent-a", "next"],
        &["--as", "agent-a", "status"],
        &["--as", "agent-a", "claim", "task-1"],
        &["--as", "agent-a", "msg", "inbox"],
        // Unnamed, the actor is the worktree's folder: still once.
        &["list"],
    ] {
        let log = calls(&s.0, args);
        for check in checks {
            let n = log.iter().filter(|l| l.contains(check)).count();
            assert!(
                n <= 1,
                "{args:?} ran `{check}` {n} times:\n{}",
                log.join("\n")
            );
        }
    }
}

/// Tier 1 round 3 of 88c280a kept nothing for a config that includes
/// another file, since included hooks could change unseen. Every git
/// command is hardened against hooks now, and a worktree is found
/// in-process whatever its config includes (an include that moves the
/// worktree still goes to git), so an include starts no `rev-parse`.
#[test]
fn a_config_with_an_include_is_found_without_git() {
    let s = setup();
    let repo = s.0.join("repo");
    fs::write(repo.join("extra.gitconfig"), "[core]\n").expect("extra");
    let ok = isolated(Command::new("git").arg("-C").arg(&repo).args([
        "config",
        "include.path",
        "../extra.gitconfig",
    ]))
    .status()
    .expect("git")
    .success();
    assert!(ok);
    let log = calls(&s.0, &["--as", "agent-a", "next"]);
    let n = log
        .iter()
        .filter(|l| l.contains("rev-parse --show-toplevel"))
        .count();
    assert_eq!(
        n,
        0,
        "an include sent discovery to git:\n{}",
        log.join("\n")
    );
}

/// Tier 1 round 4 of 6754aba: the system config named by
/// `$GIT_CONFIG_SYSTEM`, and the user's XDG config when
/// `$XDG_CONFIG_HOME` is empty, are looked at too: an include in either
/// means every open checks. A plain worktree is found in-process, so
/// `$GIT_CEILING_DIRECTORIES` (set to a folder above nothing here) sends
/// the check to git, where the log counts it.
#[test]
fn includes_in_the_system_and_xdg_configs_are_seen() {
    let s = setup();
    let system = s.0.join("system.gitconfig");
    fs::write(&system, "[include]\n\tpath = other.gitconfig\n").expect("system");
    let system = system.to_str().expect("utf-8").to_string();
    let xdg = s.0.join(".config/git");
    fs::create_dir_all(&xdg).expect("xdg");
    fs::write(xdg.join("config"), "[include]\n\tpath = other.gitconfig\n").expect("xdg");
    let toplevels = |log: &[String]| {
        log.iter()
            .filter(|l| l.contains("rev-parse --show-toplevel"))
            .count()
    };
    let next = ["--as", "agent-a", "next"];
    // The XDG config, found through HOME with XDG_CONFIG_HOME empty.
    let log = calls_with(
        &s.0,
        &next,
        &[
            ("GIT_CONFIG_GLOBAL", None),
            ("XDG_CONFIG_HOME", Some("")),
            ("GIT_CEILING_DIRECTORIES", Some("/nonexistent-ceiling")),
        ],
    );
    assert!(
        toplevels(&log) > 1,
        "XDG include missed:\n{}",
        log.join("\n")
    );
    // The system config, with GIT_CONFIG_NOSYSTEM false.
    fs::remove_file(xdg.join("config")).expect("rm");
    let log = calls_with(
        &s.0,
        &next,
        &[
            ("GIT_CONFIG_NOSYSTEM", Some("false")),
            ("GIT_CONFIG_SYSTEM", Some(system.as_str())),
            ("GIT_CEILING_DIRECTORIES", Some("/nonexistent-ceiling")),
        ],
    );
    assert!(
        toplevels(&log) > 1,
        "system include missed:\n{}",
        log.join("\n")
    );
}

/// With a graph checkout (`install` makes `.worktrees/graph`), `agents
/// status` checks it for repair in-process: its identity, the index
/// against HEAD, the worktree against the index and the index flags start
/// no git. (`status` makes the same check, then its settlement reads.)
#[test]
fn a_graph_checkout_s_repair_check_starts_no_git() {
    // A 0.7 graph of `init`'s, in place of the shared fixture's.
    let s = setup_in("sha1");
    let repo = s.0.join("repo");
    fs::remove_dir_all(&repo).expect("fixture");
    fs::create_dir_all(&repo).expect("repo");
    let mdkg = |args: &[&str]| {
        let out = isolated(
            Command::new(env!("CARGO_BIN_EXE_mdkg"))
                .arg("--root")
                .arg(&repo),
        )
        .args(args)
        .arg("--json")
        .env("HOME", &s.0)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("mdkg");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    };
    let git = |args: &[&str]| {
        let ok = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    };
    common::test_git::init(&repo, "main");
    mdkg(&["init"]);
    git(&["add", ".mdkg"]);
    git(&["commit", "-q", "-m", "graph"]);
    mdkg(&["install"]);
    assert!(
        repo.join(".worktrees/graph/.mdkg").is_dir(),
        "a graph checkout"
    );
    let log = calls(&s.0, &["agents", "status", "--no-probe"]);
    assert!(log.is_empty(), "started git:\n{}", log.join("\n"));
}

/// The ledger's operations run in the kernel through the registry: on a
/// format 0.7 graph, a write, its reads and the gate's walks start no git.
#[test]
fn the_ledger_s_operations_start_no_git() {
    let s = setup_in("sha1");
    let repo = s.0.join("repo");
    fs::remove_dir_all(&repo).expect("fixture");
    fs::create_dir_all(&repo).expect("repo");
    let mdkg = |args: &[&str]| {
        let out = isolated(
            Command::new(env!("CARGO_BIN_EXE_mdkg"))
                .arg("--root")
                .arg(&repo),
        )
        .args(args)
        .arg("--json")
        .env("HOME", &s.0)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("mdkg");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("json")
    };
    let git = |args: &[&str]| {
        let ok = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    };
    common::test_git::init(&repo, "main");
    mdkg(&["init"]);
    let made = mdkg(&["new", "task", "Fix the login page"]);
    let task = made["data"]["node"]["id"].as_str().expect("id").to_string();
    git(&["add", ".mdkg"]);
    git(&["commit", "-q", "-m", "graph"]);
    let t = task.as_str();
    let person = "human:tester";
    for args in [
        &["--as", person, "entry", "ask", t, "--title", "Which page?"][..],
        &["--as", person, "entry", "list", t],
        &["--as", person, "entry", "list", "--all"],
        &["--as", person, "entry", "show", t, "Q1"],
        &["--as", person, "entry", "gate", t],
        &["--as", person, "entry", "withdraw", t, "Q1"],
    ] {
        let (log, out) = observed_with(&s.0, args, &[]);
        assert_eq!(out["ok"], true, "{args:?}: {out}");
        assert!(log.is_empty(), "{args:?} started git:\n{}", log.join("\n"));
    }
}

/// `graph commit` on an installed graph checkout starts no git process
/// but the committer identity's one `git var` (the one read every graph
/// writer makes once a process): status, blobs, trees, the commit, the
/// branch's swap and the index are written in-process.
#[test]
fn a_graph_commit_starts_only_the_identity_read() {
    let s = setup_in("sha1");
    let repo = s.0.join("repo");
    fs::remove_dir_all(&repo).expect("fixture");
    fs::create_dir_all(&repo).expect("repo");
    let mdkg = |args: &[&str]| {
        let out = isolated(
            Command::new(env!("CARGO_BIN_EXE_mdkg"))
                .arg("--root")
                .arg(&repo),
        )
        .args(args)
        .arg("--json")
        .env("HOME", &s.0)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("mdkg");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    };
    let git = |args: &[&str]| {
        let ok = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    };
    common::test_git::init(&repo, "main");
    git(&["config", "user.name", "Spawn Test"]);
    git(&["config", "user.email", "spawn@example.invalid"]);
    mdkg(&["init"]);
    git(&["add", ".mdkg"]);
    git(&["commit", "-q", "-m", "graph"]);
    mdkg(&["install"]);
    let graph = repo.join(".worktrees/graph");
    fs::create_dir_all(graph.join(".mdkg/work")).expect("work");
    // A new file, then an edit of the file it committed: a tracked change
    // the repair check sees, whose restore guidance (which reads through
    // git) the commit's check doesn't build.
    for (text, message) in [
        ("# By hand\n", "graph: by hand"),
        ("# Edited\n", "graph: edited"),
    ] {
        fs::write(graph.join(".mdkg/work/hand.md"), text).expect("node");
        let (log, value) = observed_with(
            &s.0,
            &[
                "--as",
                "w1",
                "graph",
                "commit",
                ".mdkg/work/hand.md",
                "-m",
                message,
            ],
            &[],
        );
        assert!(value["data"]["commit"].is_string(), "{value}");
        let other: Vec<&String> = log
            .iter()
            .filter(|l| !l.ends_with("var GIT_COMMITTER_IDENT"))
            .collect();
        assert!(
            other.is_empty(),
            "{message} started git:\n{}",
            log.join("\n")
        );
        assert!(log.len() <= 1, "{log:#?}");
    }
}

/// The four commands e-gitcache measures, on a graph with 50 agents.
const MEASURED: &[&[&str]] = &[
    &["--as", "w1", "status"],
    &[
        "--as", "w1", "msg", "send", "--to", "w2", "--kind", "note", "--text", "hi",
    ],
    &["--as", "w1", "agents", "status"],
    &["--as", "w1", "claim", "task-1"],
];

/// [`setup`] with 50 agent definitions committed.
fn setup_with_agents() -> Scratch {
    setup_with_agents_in("sha1")
}

fn setup_with_agents_in(format: &str) -> Scratch {
    let s = setup_in(format);
    let repo = s.0.join("repo");
    let agents = repo.join(".mdkg/agents");
    fs::create_dir_all(&agents).expect("agents");
    for i in 0..50 {
        fs::write(
            agents.join(format!("w{i}.json")),
            r#"{"schema":"mdkg.agent.v1","harness":"claude","role":"worker","instructions":"x","reports_to":"orchestrator","mode":"auto"}"#,
        )
        .expect("agent");
    }
    for args in [&["add", "."][..], &["commit", "-q", "-m", "agents"]] {
        let ok = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    }
    s
}

/// e-gitcache step 1: the git calls each measured command makes, by
/// subcommand. Run with `--ignored --nocapture`.
#[test]
#[ignore = "measurement: prints git spawns per command"]
fn measure_git_spawns_per_command() {
    let s = setup_with_agents();
    // A Claude that only says it's logged in, and records nothing.
    let stub = s.0.join("claude-stub");
    fs::write(
        &stub,
        "#!/bin/sh\necho '{\"loggedIn\": true, \"authMethod\": \"claude.ai\"}'\n",
    )
    .expect("stub");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod");
    let fake_claude = stub.to_str().expect("utf-8").to_string();
    // `agents status` asks each harness whether it's logged in: a stub
    // Claude, never the real Keychain, and no inherited harness overrides.
    let vars = [
        ("MDKG_RUN_CLAUDE", Some(fake_claude.as_str())),
        ("MDKG_RUN_SECURITY", Some("/usr/bin/false")),
        ("MDKG_RUN_CODEX", None),
        ("MDKG_RUN_OPENCODE", None),
        ("MDKG_RUN_MDKG", None),
    ];
    for args in MEASURED {
        let log = calls_with(&s.0, args, &vars);
        let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
        for line in &log {
            // From the subcommand on, without the hardening flags and paths.
            let words: Vec<&str> = line.split_whitespace().collect();
            let at = words
                .iter()
                .position(|w| {
                    [
                        "rev-parse",
                        "config",
                        "cat-file",
                        "ls-tree",
                        "status",
                        "for-each-ref",
                    ]
                    .contains(w)
                })
                .unwrap_or(0);
            let tail = words[at..]
                .iter()
                .map(|w| {
                    if w.contains('/') {
                        "<path>"
                    } else if w.len() >= 40 && w.bytes().all(|b| b.is_ascii_hexdigit()) {
                        "<oid>"
                    } else {
                        w
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            *seen.entry(tail).or_default() += 1;
        }
        eprintln!("== {} : {} spawns", args.join(" "), log.len());
        for (call, n) in seen {
            eprintln!("  {n} {call}");
        }
    }
}

/// Opus final #16701 item 2 (e-gitcache item 5), in checkout mode with no
/// registered graph checkout only: a send looks the committed config up
/// in-process (no `ls-tree`; its bytes come through the in-process object
/// reader), however many steps (the store's ack grace, the mail store,
/// the send itself) consult it. Ref mode and a registered checkout read it
/// on other paths, which this doesn't cover.
#[test]
fn a_checkout_mode_send_looks_up_the_committed_config_once() {
    let s = setup();
    let log = calls(
        &s.0,
        &[
            "--as", "agent-a", "msg", "send", "--to", "agent-b", "--kind", "note", "--text", "hi",
        ],
    );
    let reads = log
        .iter()
        .filter(|l| l.contains("ls-tree") && l.ends_with(".mdkg/config.json"))
        .count();
    assert_eq!(reads, 0, "{}", log.join("\n"));
}

/// The git subcommands a log ran, sorted: what a run asked git, without
/// its paths and object ids.
fn subcommands(log: &[String]) -> Vec<String> {
    const KNOWN: &[&str] = &[
        "rev-parse",
        "config",
        "cat-file",
        "ls-tree",
        "status",
        "for-each-ref",
        "symbolic-ref",
        "show-ref",
        "worktree",
    ];
    let mut out: Vec<String> = log
        .iter()
        .map(|line| {
            line.split_whitespace()
                .find(|w| KNOWN.contains(w))
                .unwrap_or("other")
                .to_string()
        })
        .collect();
    out.sort();
    out
}

/// The recipient check reads the committed agents (their names and
/// `reports_to`) in the send's one committed-config lookup: mail to a
/// defined agent, to a name nobody answers to, and a channel post (which
/// isn't checked) ask git the same things, on a graph with 50 agents.
#[test]
fn the_recipient_check_starts_no_git_process() {
    let s = setup_with_agents();
    calls(
        &s.0,
        &["--as", "w1", "room", "create", "ops", "--member", "w2"],
    );
    let post = calls(
        &s.0,
        &[
            "--as", "w1", "msg", "send", "--room", "ops", "--kind", "note", "--text", "hi",
        ],
    );
    for to in ["w2", "nobody"] {
        let send = calls(
            &s.0,
            &[
                "--as", "w1", "msg", "send", "--to", to, "--kind", "note", "--text", "hi",
            ],
        );
        assert_eq!(
            subcommands(&send),
            subcommands(&post),
            "{to}:\n{}\n-- post:\n{}",
            send.join("\n"),
            post.join("\n")
        );
    }
}

/// Git setup is outside the measured command. Templates retain the graph
/// and its history; each measured command gets a fresh copy and log.
fn fixture_git(repo: &Path, args: &[&str]) {
    let out = isolated(Command::new("git").arg("-C").arg(repo).args(args))
        .output()
        .expect("fixture git");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// Sized from a working graph on 2026-11-12: 127 definitions, 423 nodes,
// 6,920 commits. Synthetic content avoids private graph or mail data.
// Bump when build_scale's output changes; the store and mail schemas
// are part of the template's key already (scale_template_version).
// Executable fingerprints deliberately do not invalidate this fixture.
const SCALE_GENERATOR_VERSION: u64 = 1;
const SCALE_AGENTS: usize = 126;
const SCALE_TASKS: usize = 420;
const SCALE_COMMITS: usize = 7_000;
const SCALE_MESSAGES: usize = 7_000;
const SCALE_GRAPH: &str = "01920000-0000-7000-8000-000000000000";
const SCALE_GOAL: &str = "goal-01920000-0000-7000-8000-000000000001";

/// The scale template's cache key: the generator's version and the store
/// and mail schemas `build_scale` writes. A schema bump rebuilds the
/// template, so a cached one never holds a store this build won't open.
fn scale_template_version() -> u64 {
    let schema = |v: &str| v.parse::<u64>().expect("a numeric schema version");
    (SCALE_GENERATOR_VERSION << 32)
        | (schema(mdkg_coord_sqlite::SCHEMA_VERSION) << 16)
        | schema(mdkg_coord_sqlite::mail::MAIL_SCHEMA_VERSION)
}

fn scale_task_id(i: usize) -> String {
    format!("task-01930000-0000-7000-8000-{i:012x}")
}

fn scale_task(i: usize, revision: usize) -> String {
    let status = if i.is_multiple_of(10) { "todo" } else { "done" };
    format!(
        "---\nid: {}\ntype: task\ntitle: Scale task {i}\nstatus: {status}\npriority: 2\ncreated: 2026-11-01T00:00:00.000Z\nupdated: 2026-11-12T00:00:00.000Z\n---\n# Requirements\n\nRevision {revision}.\n{}",
        scale_task_id(i),
        "A synthetic requirement keeps the graph document at a realistic size.\n".repeat(120),
    )
}

fn build_scale(repo: &Path) {
    use std::io::Write as _;
    use std::process::Stdio;

    common::test_git::init(repo, "main");
    // One import builds real Git objects, ancestry and changed graph
    // blobs without 7,000 fixture commit processes.
    let mut child = isolated(
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["fast-import", "--quiet"]),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .expect("fast-import");
    let mut input = std::io::BufWriter::new(child.stdin.take().expect("import stdin"));
    let blob =
        |input: &mut std::io::BufWriter<std::process::ChildStdin>, path: &str, bytes: &str| {
            writeln!(
                input,
                "M 100644 inline {path}\ndata {}\n{bytes}",
                bytes.len()
            )
            .expect("import blob");
        };
    for revision in 0..SCALE_COMMITS {
        let message = format!("Scale revision {revision}");
        writeln!(
            input,
            "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{message}",
            1_793_500_000 + revision,
            message.len(),
        ).expect("import commit");
        if revision == 0 {
            blob(
                &mut input,
                ".mdkg/config.json",
                &serde_json::json!({
                    "schema_version": 3, "format_version": "0.7", "graph_id": SCALE_GRAPH,
                    "work": {"location": "git"},
                    "coordination": {"messages": {"ack_grace_days": 7}}
                })
                .to_string(),
            );
            blob(&mut input, ".gitignore", ".mdkg/index/\n.worktrees/\n");
            for i in 0..SCALE_AGENTS {
                blob(
                    &mut input,
                    &format!(".mdkg/agents/w{i:03}.json"),
                    &serde_json::json!({
                        "schema":"mdkg.agent.v1", "harness":"claude", "role":"worker",
                        "reports_to":"orchestrator", "mode":"auto",
                        "instructions":"Read the assigned task and report its evidence. ".repeat(80)
                    })
                    .to_string(),
                );
            }
            for room in 0..7 {
                let id = format!("goal-01920000-0000-7000-8000-{:012x}", room + 1);
                let scope = (room * 60..(room + 1) * 60)
                    .map(scale_task_id)
                    .collect::<Vec<_>>()
                    .join(", ");
                blob(
                    &mut input,
                    &format!(".mdkg/work/goal-{room}.md"),
                    &format!(
                        "---\nid: {id}\ntype: goal\ntitle: Scale goal {room}\nstatus: todo\ngoal_state: active\ngoal_condition: Scoped tasks finish\nscope_refs: [{scope}]\ncreated: 2026-11-01T00:00:00.000Z\nupdated: 2026-11-12T00:00:00.000Z\n---\n# Objective\nComplete this room's work.\n"
                    ),
                );
            }
            for i in 0..SCALE_TASKS {
                blob(
                    &mut input,
                    &format!(".mdkg/work/task-{i}.md"),
                    &scale_task(i, revision),
                );
            }
        } else {
            let i = revision % SCALE_TASKS;
            blob(
                &mut input,
                &format!(".mdkg/work/task-{i}.md"),
                &scale_task(i, revision),
            );
        }
        writeln!(input).expect("import separator");
    }
    writeln!(input, "done").expect("finish import");
    drop(input);
    let out = child.wait_with_output().expect("import exits");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fixture_git(repo, &["reset", "--hard", "-q", "main"]);
    // Seed through the store API so room/mail history also costs no
    // per-message CLI process. No path-dependent worktree records exist.
    let mut store = mdkg_coord_sqlite::Store::open_with(
        &repo.join(".git/mdkg/coord.sqlite"),
        7_200_000,
        mdkg_coord_sqlite::Upgrade::Allow,
    )
    .expect("scale store");
    for room in 0..7 {
        let members = (room * 18..(room + 1) * 18)
            .map(|i| format!("w{i:03}"))
            .collect::<Vec<_>>();
        store
            .room_create(&format!("room-{room}"), "orchestrator", &members, 1)
            .expect("room");
    }
    for i in 0..SCALE_MESSAGES {
        use mdkg_coord_sqlite::mail::{Outgoing, Retention, To};
        store
            .send(&Outgoing {
                message_id: format!("scale-message-{i:05}"),
                context_id: None,
                kind: "note".into(),
                sender: "orchestrator".into(),
                via: None,
                sender_mailboxes: vec!["orchestrator".into()],
                to: To::Mailboxes(vec![format!("w{:03}", i % SCALE_AGENTS)]),
                reference_ids: Vec::new(),
                parts: serde_json::json!([{"kind":"text", "text":format!("Scale history {i}")}]),
                retention: Retention::Durable,
                human_hold_days: 7,
                now_ms: 1_794_000_000_000 + i as u64,
            })
            .expect("scale message");
    }
    assert_eq!(store.rooms().expect("rooms").len(), 7);
}

#[test]
fn real_scale_spawn_budgets() {
    let scratch = setup();
    let scale = scratch.0.join("scale");
    fs::create_dir(&scale).expect("scale folder");
    common::template::copy_versioned(
        "git-spawns-scale",
        scale_template_version(),
        build_scale,
        &scale,
    );
    // Prove the template actually holds the specified ancestry and graph.
    let history = isolated(
        Command::new("git")
            .arg("-C")
            .arg(&scale)
            .args(["rev-list", "--count", "HEAD"]),
    )
    .output()
    .expect("history");
    assert!(history.status.success());
    assert_eq!(
        String::from_utf8_lossy(&history.stdout).trim(),
        SCALE_COMMITS.to_string()
    );
    assert_eq!(
        fs::read_dir(scale.join(".mdkg/agents"))
            .expect("definitions")
            .count(),
        SCALE_AGENTS
    );
    assert_eq!(
        fs::read_dir(scale.join(".mdkg/work"))
            .expect("nodes")
            .count(),
        SCALE_TASKS + 7
    );
    let stub = scratch.0.join("claude-stub");
    fs::write(
        &stub,
        "#!/bin/sh\necho '{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}'\n",
    )
    .expect("stub");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod");
    // A positive control keeps a broken PATH logger from reporting a
    // false zero after a kernel migration. Each observation resets it.
    let control = scratch.0.join("spawns.log");
    fs::write(&control, "").expect("control log");
    let probe = isolated(Command::new("git").arg("--version"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                scratch.0.join("shim").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("SPAWN_LOG", &control)
        .output()
        .expect("logger control");
    assert!(probe.status.success());
    assert!(
        fs::read_to_string(control)
            .expect("control log")
            .contains("--version")
    );
    let fake = stub.to_str().expect("stub path");
    let vars = [
        ("MDKG_RUN_CLAUDE", Some(fake)),
        ("MDKG_RUN_SECURITY", Some("/usr/bin/false")),
        ("MDKG_RUN_CODEX", None),
        ("MDKG_RUN_OPENCODE", None),
        ("MDKG_RUN_MDKG", None),
    ];
    // The ceilings are the guard's baseline, guard/git-spawn-budgets.toml,
    // and the guard's rule checks the counts against them (one
    // implementation). Each command is labelled as the baseline names it,
    // with `<goal>` and `<task>` for the scale graph's goal and first
    // task, and `<first>` for its history's first commit. No harness or
    // fixture-setup process is counted.
    let task0 = scale_task_id(0);
    // The scale history's first commit, for a range over all of it.
    let first = isolated(Command::new("git").arg("-C").arg(&scale).args([
        "rev-list",
        "--max-parents=0",
        "HEAD",
    ]))
    .output()
    .expect("first commit");
    assert!(first.status.success());
    let first = String::from_utf8_lossy(&first.stdout).trim().to_owned();
    let mut measured = std::collections::BTreeMap::new();
    let mut logs = Vec::new();
    for (label, op) in [
        ("agents status", &["agents", "status"][..]),
        ("agents events", &["agents", "events"][..]),
        ("agents list", &["agents", "list"][..]),
        ("agents turns w001", &["agents", "turns", "w001"][..]),
        ("config show", &["config", "show"][..]),
        (
            "msg inbox --limit 50",
            &["msg", "inbox", "--limit", "50"][..],
        ),
        ("goal next <goal>", &["goal", "next", SCALE_GOAL][..]),
        ("entry list <task>", &["entry", "list", &task0][..]),
        ("entry list --all", &["entry", "list", "--all"][..]),
        ("entry gate <task>", &["entry", "gate", &task0][..]),
        ("list", &["list"][..]),
        ("show <goal>", &["show", SCALE_GOAL][..]),
        (
            "search synthetic requirement",
            &["search", "synthetic", "requirement"][..],
        ),
        (
            "pack <goal> --query synthetic",
            &["pack", SCALE_GOAL, "--query", "synthetic"][..],
        ),
        ("graph ready", &["graph", "ready"][..]),
        (
            "graph critical-path <goal>",
            &["graph", "critical-path", SCALE_GOAL][..],
        ),
        (
            "graph changed-paths <first> refs/heads/main --three-dot",
            &[
                "graph",
                "changed-paths",
                first.as_str(),
                "refs/heads/main",
                "--three-dot",
            ][..],
        ),
        ("index rebuild", &["index", "rebuild"][..]),
        ("goal pause <goal>", &["goal", "pause", SCALE_GOAL][..]),
        (
            "goal activate <goal>",
            &["goal", "activate", SCALE_GOAL][..],
        ),
        ("goal done <goal>", &["goal", "done", SCALE_GOAL][..]),
        ("node edit <task>", &["node", "edit", &task0][..]),
        ("main observe", &["main", "observe"][..]),
    ] {
        fs::remove_dir_all(scratch.0.join("repo")).expect("old copy");
        fs::create_dir(scratch.0.join("repo")).expect("new copy");
        copy_tree(&scale, &scratch.0.join("repo"));
        let mut args = vec!["--as", "w000"];
        args.extend_from_slice(op);
        let (calls, value) = observed_with(&scratch.0, &args, &vars);
        let data = &value["data"];
        match op[0] {
            "agents" if op[1] == "events" => {
                assert_eq!(value["schema"], "mdkg.agents.events.v1", "{value}");
                assert!(data["events"].is_array(), "{value}");
            }
            "agents" if op[1] == "turns" => {
                assert_eq!(value["schema"], "mdkg.agents.turns.v1", "{value}");
                assert_eq!(data["agent"], "w001", "{value}");
            }
            "agents" => assert_eq!(
                data["agents"].as_array().expect("agents").len(),
                SCALE_AGENTS
            ),
            "config" => {
                assert_eq!(data["values"]["graph_id"], SCALE_GRAPH);
                let agents = data["values"]["agents"].as_object().expect("definitions");
                // Effective settings also contain the built-in defaults.
                for i in 0..SCALE_AGENTS {
                    assert_eq!(agents[&format!("w{i:03}")]["harness"], "claude");
                }
            }
            "msg" => {
                let messages = data["messages"].as_array().expect("messages");
                assert_eq!(messages.len(), 50, "{value}");
                assert!(messages.iter().all(|m| {
                    m["sender"] == "orchestrator"
                        && m["parts"][0]["text"]
                            .as_str()
                            .is_some_and(|text| text.starts_with("Scale history "))
                }));
            }
            "goal" if op[1] == "next" => {
                assert_eq!(data["goal"]["id"], SCALE_GOAL);
                assert_eq!(data["node"]["id"], scale_task_id(0));
            }
            "goal" => {
                // Activating one of the scale graph's seven active goals
                // pauses the other six in the same commit.
                let (schema, state, changesets) = match op[1] {
                    "pause" => ("mdkg.goal.pause.v1", "paused", 1),
                    "activate" => ("mdkg.goal.activate.v1", "active", 7),
                    _ => ("mdkg.goal.done.v1", "achieved", 1),
                };
                assert_eq!(value["schema"], schema, "{value}");
                assert_eq!(data["goal"]["id"], SCALE_GOAL, "{value}");
                assert_eq!(data["goal"]["fields"]["goal_state"], state, "{value}");
                assert_eq!(
                    data["changesets"].as_array().expect("changesets").len(),
                    changesets,
                    "{value}"
                );
            }
            "entry" if op[2] == "--all" => {
                assert!(data["nodes"].is_array(), "{value}");
            }
            "entry" => {
                assert_eq!(data["node"], task0, "{value}");
                if op[1] == "gate" {
                    assert_eq!(data["ok"], true, "{value}");
                }
            }
            "list" => assert!(
                data["count"].as_u64().expect("count") >= SCALE_TASKS as u64,
                "{value}"
            ),
            "show" => assert_eq!(data["node"]["id"], SCALE_GOAL, "{value}"),
            "pack" => assert_eq!(
                data["nodes"][0]["qid"],
                format!("root:{SCALE_GOAL}"),
                "{value}"
            ),
            "search" => assert_eq!(
                data["count"].as_u64().expect("count"),
                SCALE_TASKS as u64,
                "{value}"
            ),
            "graph" if op[1] == "changed-paths" => {
                assert_eq!(value["schema"], "mdkg.graph.changed-paths.v1", "{value}");
                assert_eq!(data["merge_base"], first.as_str(), "{value}");
                assert!(
                    !data["paths"].as_array().expect("paths").is_empty(),
                    "{value}"
                );
            }
            "graph" if op[1] == "ready" => {
                assert_eq!(value["schema"], "mdkg.graph.ready.v1", "{value}");
                assert!(data["count"].as_u64().expect("count") >= 1, "{value}");
            }
            "graph" => {
                assert_eq!(value["schema"], "mdkg.graph.critical-path.v1", "{value}");
                assert_eq!(data["goal"]["id"], SCALE_GOAL, "{value}");
            }
            "index" => {
                assert_eq!(value["schema"], "mdkg.index.rebuild.v1", "{value}");
                assert_eq!(data["sync"]["rebuilt"], true, "{value}");
                assert!(
                    data["index"]["nodes"].as_u64().expect("nodes") >= SCALE_TASKS as u64,
                    "{value}"
                );
            }
            "node" => {
                assert_eq!(value["schema"], "mdkg.node.edit.v1", "{value}");
                assert_eq!(data["node"], task0, "{value}");
                assert_eq!(data["kept"], false, "{value}");
            }
            "main" => {
                assert_eq!(data["change"], "advanced", "{value}");
                assert_eq!(data["commits"], SCALE_COMMITS as u64, "{value}");
            }
            _ => unreachable!(),
        }
        eprintln!("scale {label}: {} git spawns", calls.len());
        measured.insert(label.to_string(), calls.len());
        logs.push(format!("{label}:\n{}", calls.join("\n")));
    }
    let top = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let wrong = mdkg_api::guard::check(
        &top,
        mdkg_api::guard::Check::GitSpawnBudgets,
        Some(&measured),
    )
    .expect("the guard's baseline")
    .expect("a measured check");
    assert!(
        wrong.is_empty(),
        "{}\n{}",
        wrong
            .iter()
            .map(|v| v.message.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        logs.join("\n")
    );
}

/// The kernel reads git in-process (the architecture boundary rule,
/// 2026-11-12): in a plain checkout, these read commands start no `git`
/// at all, on a graph with 50 agents. (`status` still reads the settled
/// history through git.)
#[test]
fn read_commands_start_no_git() {
    read_commands_start_no_git_in("sha1", false);
}

/// The same in a SHA-256 repository, and in one whose config includes
/// another file that sets nothing that moves the worktree.
#[test]
fn read_commands_start_no_git_in_sha256_or_with_an_include() {
    read_commands_start_no_git_in("sha256", false);
    read_commands_start_no_git_in("sha1", true);
}

/// The view a test round opens with: commits as given, no main ref, and
/// one node its commits name, so reads build a named-task hold.
struct RoundEnv;

impl mdkg_coord_sqlite::entries::Env for RoundEnv {
    fn trailers(
        &self,
        _base: &str,
        _head: &str,
    ) -> Result<mdkg_coord_sqlite::ledger::Trailers, mdkg_coord_sqlite::entries::EntryError> {
        Ok(mdkg_coord_sqlite::ledger::Trailers {
            tasks: ["01920000-0000-7000-8000-0000000000bb".to_string()].into(),
            ..Default::default()
        })
    }
    fn node(
        &self,
        h: &str,
    ) -> Result<mdkg_coord_sqlite::ledger::NodeLink, mdkg_coord_sqlite::entries::EntryError> {
        mdkg_coord_sqlite::ledger::NodeLink::of(h)
            .map_err(|_| mdkg_coord_sqlite::entries::EntryError::NodeNotFound(h.into()))
    }
    fn commit(&self, sha: &str) -> Result<String, mdkg_coord_sqlite::entries::EntryError> {
        Ok(sha.into())
    }
    fn contains(&self, _a: &str, _h: &str) -> Result<bool, mdkg_coord_sqlite::entries::EntryError> {
        Ok(false)
    }
    fn holds(&self, _actor: &str, _role: &str) -> bool {
        false
    }
    fn main_tips(&self) -> Result<Option<Vec<String>>, mdkg_coord_sqlite::entries::EntryError> {
        Ok(None)
    }
}

fn read_commands_start_no_git_in(format: &str, include: bool) {
    let s = setup_with_agents_in(format);
    let repo = s.0.join("repo");
    if include {
        fs::write(s.0.join("extra.gitconfig"), "[user]\n\tname = Someone\n").expect("extra");
        let ok = isolated(Command::new("git").arg("-C").arg(&repo).args([
            "config",
            "include.path",
            "../../extra.gitconfig",
        ]))
        .status()
        .expect("git")
        .success();
        assert!(ok);
    }
    // A goal to pull from, made before anything is counted.
    let made = isolated(
        Command::new(env!("CARGO_BIN_EXE_mdkg"))
            .arg("--root")
            .arg(&repo),
    )
    .args(["new", "goal", "Ship the thing", "--json"])
    .env("HOME", &s.0)
    .output()
    .expect("new goal");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stdout)
    );
    let made: serde_json::Value = serde_json::from_slice(&made.stdout).expect("json");
    let goal = made["data"]["node"]["id"]
        .as_str()
        .expect("goal id")
        .to_string();
    // A skill to show.
    let skill = repo.join(".mdkg/skills/demo");
    fs::create_dir_all(&skill).expect("skill");
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\ndescription: d\n---\nBody.\n",
    )
    .expect("skill");
    let git = |args: &[&str]| -> String {
        let out = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "goal"]);
    // A review round with an unmerged head, so goal next's holds read the
    // ledger's rounds and their heads' ancestry, made before anything is
    // counted. (This graph's ids aren't UUIDs, so the round names one.)
    let base = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "-c", "work"]);
    git(&["commit", "-q", "--allow-empty", "-m", "work"]);
    let head = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "-"]);
    let mut store = mdkg_coord_sqlite::Store::open_with(
        &PathBuf::from(git(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]))
        .join("mdkg/coord.sqlite"),
        7_200_000,
        mdkg_coord_sqlite::Upgrade::Allow,
    )
    .expect("store");
    store
        .entry_open_round(
            &mdkg_coord_sqlite::ledger::NodeLink::of("task-01920000-0000-7000-8000-0000000000aa")
                .expect("node"),
            "review",
            (&base, &head),
            &["w2".to_string()],
            "orchestrator",
            "rr-spawns",
            1,
            mdkg_coord_sqlite::entries::rounds::RoundKind::Code,
            &RoundEnv,
        )
        .expect("round");
    drop(store);
    // Mail for w1, so its waits below return at once instead of timing out.
    calls(
        &s.0,
        &[
            "--as", "w2", "msg", "send", "--to", "w1", "--kind", "note", "--text", "hi",
        ],
    );
    for args in [
        &["--as", "w1", "agents", "status", "--no-probe"][..],
        &["--as", "w1", "agents", "events"],
        &["--as", "w1", "agents", "list"],
        &["--as", "w1", "agents", "turns", "w1"],
        &["--as", "w1", "config", "show"],
        &["--as", "w1", "goal", "next", goal.as_str()],
        &["--as", "w1", "graph", "ready"],
        &["--as", "w1", "list"],
        &["--as", "w1", "show", goal.as_str()],
        &["--as", "w1", "search", "demo"],
        &["--as", "w1", "pack", goal.as_str()],
        &["--as", "w1", "graph", "critical-path", goal.as_str()],
        &["--as", "w1", "graph", "refs", goal.as_str()],
        &["--as", "w1", "graph", "backrefs", goal.as_str()],
        &["--as", "w1", "index", "status"],
        &["--as", "w1", "refs", "--foreign"],
        &["--as", "w1", "scratch", "path"],
        // Code main: the first observation walks the whole history, and
        // the lookup that follows answers by key, both in-process.
        &["--as", "w1", "main", "observe"],
        &["--as", "w1", "main", "contains", "--commit", base.as_str()],
        &["--as", "w1", "msg", "inbox"],
        // The long poll runs its kernel handler: a wait that finds mail,
        // unnamed and named, starts no git process either.
        &["--as", "w1", "msg", "wait", "--timeout", "0"],
        &[
            "--as",
            "w1",
            "msg",
            "wait",
            "--watch",
            "spawns",
            "--timeout",
            "0",
        ],
        &["--as", "w1", "next"],
        &["--as", "w1", "skills", "list"],
        &["--as", "w1", "skills", "show", "demo"],
        &["--as", "w1", "status"],
        // An ack runs its kernel handler, just like an in-process ack.
        &["--as", "w1", "msg", "ack", "--through", "1000"],
    ] {
        let log = calls(&s.0, args);
        assert!(
            log.is_empty(),
            "{format} include={include} {args:?} started git:\n{}",
            log.join("\n")
        );
    }
    let (log, answer) = observed_with(
        &s.0,
        &["--as", "w1", "main", "contains", "--commit", head.as_str()],
        &[],
    );
    assert!(
        log.is_empty(),
        "{format} main contains started git: {log:?}"
    );
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["data"]["commits"][0]["contained"], false, "{answer}");
    // A commit range's changed paths, two-dot and three-dot, by full id
    // and full ref: answered in-process, never refused here.
    for three_dot in [false, true] {
        let mut args = vec![
            "--as",
            "w1",
            "graph",
            "changed-paths",
            base.as_str(),
            "refs/heads/work",
        ];
        if three_dot {
            args.push("--three-dot");
        }
        let (log, answer) = observed_with(&s.0, &args, &[]);
        assert!(
            log.is_empty(),
            "{format} include={include} {args:?} started git: {log:?}"
        );
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["data"]["head"], head.as_str(), "{answer}");
        assert_eq!(answer["data"]["paths"], serde_json::json!([]), "{answer}");
    }
}

/// `graph changed-paths` finds its repository with no git process where
/// the config sets `core.worktree` (review V1 F1), and reads a full ref
/// holding `@` and braces in-process (F2). The CLI's front end and the
/// worktree trust check answer `core.worktree` in-process too (V2 F3), so
/// `changed-paths`, `list` and `graph ready` start no git at all, whether
/// the setting is absolute or relative to the git folder.
#[test]
fn changed_paths_adds_no_git_with_core_worktree_set() {
    let s = setup();
    let repo = s.0.join("repo");
    let git = |args: &[&str]| {
        let out = isolated(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                .args(args),
        )
        .output()
        .expect("git");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let base = git(&["rev-parse", "HEAD"]);
    fixture_git(&repo, &["switch", "-q", "-c", "feature@x{1}"]);
    fs::write(repo.join("f.txt"), "f\n").expect("file");
    fixture_git(&repo, &["add", "f.txt"]);
    fixture_git(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.invalid",
            "commit",
            "-q",
            "-m",
            "f",
        ],
    );
    let head = git(&["rev-parse", "HEAD"]);
    fixture_git(&repo, &["switch", "-q", "main"]);
    for setting in [repo.to_string_lossy().into_owned(), "..".to_owned()] {
        fixture_git(&repo, &["config", "core.worktree", &setting]);
        for three_dot in [false, true] {
            let mut args = vec![
                "--as",
                "w1",
                "graph",
                "changed-paths",
                "refs/heads/main",
                "refs/heads/feature@x{1}",
            ];
            if three_dot {
                args.push("--three-dot");
            }
            let (log, answer) = observed_with(&s.0, &args, &[]);
            assert!(log.is_empty(), "{setting} {args:?} started git: {log:?}");
            assert_eq!(answer["data"]["base"], base.as_str(), "{answer}");
            assert_eq!(answer["data"]["head"], head.as_str(), "{answer}");
            assert_eq!(
                answer["data"]["paths"],
                serde_json::json!(["f.txt"]),
                "{answer}"
            );
        }
        for args in [
            &["--as", "w1", "list"][..],
            &["--as", "w1", "graph", "ready"],
        ] {
            let (log, _) = observed_with(&s.0, args, &[]);
            assert!(log.is_empty(), "{setting} {args:?} started git: {log:?}");
        }
    }
}

/// An open settlement queue used to start merge-base and rev-list once
/// per changeset even though the shared history reader serves both.
#[test]
fn status_with_an_open_queue_reads_history_without_git() {
    use mdkg_coord::{Changes, Command as CoordCommand, Mode, Outcome, Scope};
    use mdkg_coord_sqlite::{Store, Upgrade, git};

    for format in ["sha1", "sha256"] {
        let s = setup_in(format);
        let repo = s.0.join("repo");
        let raw = |args: &[&str]| {
            isolated(Command::new("git").arg("-C").arg(&repo).args(args))
                .output()
                .expect("fixture git")
        };
        let oid = |name: &str| {
            let out = raw(&["rev-parse", name]);
            assert!(out.status.success());
            String::from_utf8(out.stdout)
                .expect("oid")
                .trim()
                .to_owned()
        };
        let root = oid("main");
        fixture_git(&repo, &["checkout", "-q", "-b", "side"]);
        let path = ".mdkg/work/task-1-basic.md";
        let body = fs::read_to_string(repo.join(path)).expect("node");
        fs::write(repo.join(path), format!("{body}\nPending branch change.\n")).expect("edit");
        fixture_git(&repo, &["commit", "-qam", "side"]);
        let side = oid("side");
        fixture_git(&repo, &["checkout", "-q", "main"]);
        fs::write(repo.join("independent.txt"), "main advances\n").expect("main edit");
        fixture_git(&repo, &["add", "independent.txt"]);
        fixture_git(&repo, &["commit", "-qm", "main"]);
        let main = oid("main");

        let trust = mdkg_git::WorktreeTrust {
            common: Some(repo.join(".git")),
            worktree: Some(repo.clone()),
        };
        mdkg_git::with_worktree_trust(&trust, || {
            let before = mdkg_git::git_runs();
            for a in [&root, &side, &main] {
                for b in [&root, &side, &main] {
                    let expected = raw(&["merge-base", "--is-ancestor", a, b]);
                    assert_eq!(
                        mdkg_git::history::is_ancestor_of(&repo, a, b).expect("ancestry"),
                        expected.status.success()
                    );
                    let expected = raw(&["rev-list", a, "--not", b, "--"]);
                    assert!(expected.status.success());
                    let expected: std::collections::BTreeSet<String> =
                        String::from_utf8(expected.stdout)
                            .expect("commits")
                            .lines()
                            .map(str::to_owned)
                            .collect();
                    assert_eq!(git::commits_not_on(&repo, a, b).expect("range"), expected);
                }
            }
            let missing = "f".repeat(side.len());
            assert!(mdkg_git::history::is_ancestor_of(&repo, &missing, "main").is_err());
            assert!(git::commits_not_on(&repo, &missing, "main").is_err());
            assert!(git::commits_not_on(&repo, "side", &missing).is_err());
            assert_eq!(
                mdkg_git::git_runs(),
                before,
                "{format}: wrappers start no git"
            );

            let mut store =
                Store::open_with(&repo.join(".git/mdkg/coord.sqlite"), 1_000, Upgrade::Allow)
                    .expect("store");
            store
                .observe_main(&repo, "main", ".mdkg")
                .expect("initial observation");
            let Outcome::Lease { lease } = store
                .execute(&CoordCommand::Claim {
                    owner: "builder".into(),
                    scope: Scope::new(path),
                    mode: Mode::Exclusive,
                    now: 1,
                    request: None,
                    node: None,
                    branch: None,
                })
                .expect("claim")
            else {
                panic!("expected lease")
            };
            fixture_git(&repo, &["checkout", "-q", "side"]);
            let outcome = store
                .execute(&CoordCommand::Commit {
                    owner: "builder".into(),
                    lease,
                    source: Some(git::head(&repo).expect("source")),
                    changes: Changes::from([(
                        Scope::new(path),
                        git::file_digest(&repo, path).expect("content"),
                    )]),
                    now: 2,
                    landed: false,
                })
                .expect("sequence");
            assert!(matches!(outcome, Outcome::Committed { .. }), "{outcome:?}");
        });
        fixture_git(&repo, &["checkout", "-q", "main"]);
        let (spawns, status) = observed_with(
            &s.0,
            &["--as", "observer", "status", "--all"],
            &[("MDKG_NOW_MS", Some("10"))],
        );
        assert_eq!(status["data"]["queue"].as_array().expect("queue").len(), 1);
        assert!(spawns.is_empty(), "{format}: {spawns:?}");

        // Ref movement must be visible on the next read, without a cached
        // negative ancestry answer or a stale list of carried commits.
        fixture_git(
            &repo,
            &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
        );
        mdkg_git::with_worktree_trust(&trust, || {
            assert!(
                mdkg_git::history::is_ancestor_of(&repo, "side", "main").expect("fresh ancestry")
            );
            assert!(
                git::commits_not_on(&repo, "side", "main")
                    .expect("fresh range")
                    .is_empty()
            );
            // A shallow boundary uses the existing native-Git compatibility
            // path rather than treating unsupported history as an empty set.
            fs::write(repo.join(".git/shallow"), format!("{root}\n")).expect("shallow boundary");
            let expected = raw(&["rev-list", "side", "--not", "main", "--"]);
            assert!(expected.status.success());
            let before = mdkg_git::git_runs();
            assert!(
                mdkg_git::history::is_ancestor_of(&repo, "side", "main").expect("shallow ancestry")
            );
            assert!(
                git::commits_not_on(&repo, "side", "main")
                    .expect("shallow range")
                    .is_empty()
            );
            assert!(
                mdkg_git::git_runs() > before,
                "unsupported history still uses git"
            );
            fs::remove_file(repo.join(".git/shallow")).expect("remove boundary");
        });
        let (spawns, status) = observed_with(
            &s.0,
            &["--as", "observer", "status", "--all"],
            &[("MDKG_NOW_MS", Some("11"))],
        );
        assert!(
            status["data"]["queue"]
                .as_array()
                .expect("queue")
                .is_empty()
        );
        assert!(spawns.is_empty(), "{format}: {spawns:?}");
    }
}

/// `done` reads history in-process: on a branch of several commits, with
/// edits, a rename and a merge, the entry gate's walks, path lists, merge
/// bases, tree and blob reads, and the settlement's tree listing start no
/// `git`. What it still starts is the node's commit, a write, and
/// the index and branch checks just before it.
#[test]
fn done_reads_history_without_git() {
    let s = setup_with_agents();
    let repo = s.0.join("repo");
    let mdkg = |args: &[&str]| {
        let out = isolated(
            Command::new(env!("CARGO_BIN_EXE_mdkg"))
                .arg("--root")
                .arg(&repo),
        )
        .args(args)
        .arg("--json")
        .env("HOME", &s.0)
        .output()
        .expect("mdkg");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("json")
    };
    common::claimable_work_template(&repo, "task");
    let made = mdkg(&["new", "task", "Fix the login page"]);
    let task = made["data"]["node"]["id"].as_str().expect("id").to_string();
    for args in [&["add", "."][..], &["commit", "-q", "-m", "task"]] {
        let ok = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    }
    // Several commits for the gate to walk: edits, a rename and a merge.
    let git = |args: &[&str]| {
        let ok = isolated(Command::new("git").arg("-C").arg(&repo).args(args))
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    };
    std::fs::create_dir_all(repo.join("src")).expect("src");
    for (i, name) in ["login.rs", "form.rs", "page.rs"].iter().enumerate() {
        std::fs::write(repo.join("src").join(name), format!("fn f{i}() {{}}\n")).expect("write");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", name]);
    }
    git(&["mv", "src/page.rs", "src/view.rs"]);
    git(&["commit", "-q", "-m", "rename"]);
    git(&["checkout", "-q", "-b", "side", "HEAD~2"]);
    std::fs::write(repo.join("src/side.rs"), "fn side() {}\n").expect("write");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "side"]);
    git(&["checkout", "-q", "-"]);
    git(&["merge", "-q", "--no-edit", "--no-ff", "side"]);
    mdkg(&["--as", "w1", "claim", task.as_str()]);
    let log = calls(&s.0, &["--as", "w1", "done", task.as_str()]);
    let reads = [
        " rev-list ",
        " log ",
        " diff-tree ",
        " diff ",
        " merge-base ",
        " ls-tree ",
        " cat-file ",
        " show-ref ",
        " --disambiguate",
        " rev-parse --verify --quiet HEAD^{commit}",
    ];
    let history: Vec<&String> = log
        .iter()
        .filter(|l| reads.iter().any(|r| format!(" {l} ").contains(r)))
        // The index check before the node's commit is part of the write.
        .filter(|l| !l.contains(" --cached "))
        .collect();
    assert!(
        history.is_empty(),
        "done read history through git:\n{}",
        history
            .iter()
            .map(|l| l.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    // The commit itself still runs git, as a write does.
    assert!(log.iter().any(|l| l.contains(" commit ")), "{log:?}");
}

/// A clone whose graph lives on a graph ref, created by `init`, with a
/// logging `git` in `<scratch>/shim`, as [`setup`] makes one.
fn setup_ref_mode() -> Scratch {
    let dir = common::temp::dir("mdkg-cli-git-spawns-ref");
    let s = Scratch::new(dir.canonical());
    let repo = s.0.join("repo");
    fs::create_dir_all(&repo).expect("repo");
    fs::write(repo.join("code.rs"), "fn main() {}\n").expect("code");
    common::test_git::init(&repo, "trunk");
    for args in [
        &["config", "user.name", "Graph Test"][..],
        &["config", "user.email", "graph@example.invalid"],
        &["add", "code.rs"],
        &["commit", "-q", "-m", "code"],
        &["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"],
    ] {
        fixture_git(&repo, args);
    }
    let mut init = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    let out = isolated(&mut init)
        .arg("--root")
        .arg(&repo)
        .args(["init", "--work", "shared", "--json"])
        .env("HOME", &s.0)
        .env("XDG_CONFIG_HOME", s.0.join(".config"))
        .env("XDG_DATA_HOME", s.0.join(".local/share"))
        .env("CODEX_HOME", s.0.join(".codex"))
        .output()
        .expect("init");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let real = String::from_utf8(
        Command::new("/bin/sh")
            .args(["-c", "command -v git"])
            .output()
            .expect("sh")
            .stdout,
    )
    .expect("utf-8");
    let shim = s.0.join("shim");
    fs::create_dir_all(&shim).expect("shim");
    fs::write(
        shim.join("git"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SPAWN_LOG\"\nexec {} \"$@\"\n",
            real.trim()
        ),
    )
    .expect("shim");
    fs::set_permissions(shim.join("git"), fs::Permissions::from_mode(0o755)).expect("chmod");
    s
}

/// The git calls `node save --stdin` makes with `body` on its input, and
/// `extra` arguments (a request id).
fn save_calls(dir: &Path, id: &str, body: &[u8], extra: &[&str]) -> Vec<String> {
    use std::io::Write as _;
    let log = dir.join("spawns.log");
    fs::write(&log, "").expect("log");
    let path = format!(
        "{}:{}",
        dir.join("shim").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
    isolated(&mut cmd)
        .arg("--root")
        .arg(dir.join("repo"))
        .args(["--as", "w1", "node", "save", id, "--stdin", "--json"])
        .args(extra)
        .env("PATH", path)
        .env("SPAWN_LOG", &log)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("XDG_DATA_HOME", dir.join(".local/share"))
        .env("CODEX_HOME", dir.join(".codex"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("node save");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(body)
        .expect("body");
    let out = child.wait_with_output().expect("node save runs");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(value["ok"], true, "{value}");
    fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(String::from)
        .collect()
}

/// A graph write starts at most two git processes: its
/// reads, hashing, trees, objects, commit and ref updates run in-process
/// through gix, leaving the user's commit identity (`git var`) and the
/// tracking-branch check's config listing, which read the user's own git
/// configuration. Lower a budget when a call goes; never raise one.
#[test]
fn a_graph_write_starts_at_most_two_git_processes() {
    const NEW: usize = 2;
    const SAVE: usize = 2;
    let s = setup_ref_mode();
    common::claimable_work_template_on_ref(&s.0.join("repo"), "refs/heads/mdkg-graph", "task");
    let (log, created) = observed_with(&s.0, &["--as", "w1", "new", "task", "Measured task"], &[]);
    assert!(log.len() <= NEW, "new started {}: {log:#?}", log.len());
    // A second write, on a graph that already has a node.
    let log = calls(&s.0, &["--as", "w1", "new", "task", "Another task"]);
    assert!(log.len() <= NEW, "new started {}: {log:#?}", log.len());
    let id = created["data"]["node"]["id"]
        .as_str()
        .expect("id")
        .to_owned();
    calls(&s.0, &["--as", "w1", "claim", &id]);
    calls(&s.0, &["--as", "w1", "node", "edit", &id]);
    let body = format!(
        "---\nid: {id}\ntype: task\ntitle: Measured task\nstatus: todo\npriority: 2\n\
         created: 2026-11-14T00:00:00.000Z\nupdated: 2026-11-14T00:00:00.000Z\n---\n\
         # Overview\n\nEdited.\n{}",
        common::ACTIVE_TASK_BODY
    );
    let log = save_calls(&s.0, &id, body.as_bytes(), &[]);
    assert!(
        log.len() <= SAVE,
        "node save started {}: {log:#?}",
        log.len()
    );
}

/// A ref-mode `node save` under a request id, and its retry with the same
/// id, which replays the receipt (read-only): the replay finds the
/// published request and reads its commit's subject with git (`git log
/// -1`, after the git runner's hook-config read): 2, pending KGITLIB.
/// Lower a budget when a call goes; never raise one. (No graph-ref scale
/// fixture exists yet; neither count walks the graph.)
#[test]
fn a_ref_mode_save_and_its_replay_start_at_most_their_budgets() {
    const SAVE: usize = 2;
    const REPLAY: usize = 2;
    let s = setup_ref_mode();
    let (_, created) = observed_with(&s.0, &["--as", "w1", "new", "task", "Saved task"], &[]);
    let id = created["data"]["node"]["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let (_, edited) = observed_with(&s.0, &["--as", "w1", "node", "edit", &id], &[]);
    let preimage = edited["data"]["preimage"]
        .as_str()
        .expect("preimage")
        .to_owned();
    let body = format!(
        "---\nid: {id}\ntype: task\ntitle: Saved task\nstatus: todo\npriority: 2\n\
         created: 2026-11-14T00:00:00.000Z\nupdated: 2026-11-14T00:00:00.000Z\n---\n\
         # Overview\n\nSaved.\n{}",
        common::ACTIVE_TASK_BODY
    );
    let request = ["--request-id", "save-replay-1", "--preimage", &preimage];
    let log = save_calls(&s.0, &id, body.as_bytes(), &request);
    assert!(
        log.len() <= SAVE,
        "node save started {}: {log:#?}",
        log.len()
    );
    let log = save_calls(&s.0, &id, body.as_bytes(), &request);
    assert!(
        log.len() <= REPLAY,
        "the replay started {}: {log:#?}",
        log.len()
    );
}

/// A read in a clone whose graph is on a graph ref binds the graph cache
/// with no git process: when the cache is at the tip, and when it has to
/// be caught up (here, rebuilt after its manifest is gone, as a clone's
/// first command builds it).
#[test]
fn a_ref_mode_read_binds_the_cache_without_git() {
    let s = setup_ref_mode();
    let (_, created) = observed_with(&s.0, &["--as", "w1", "new", "task", "Read task"], &[]);
    let id = created["data"]["node"]["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let manifest = s.0.join("repo/.git/mdkg/graph/cache.json");
    for stale in [false, true] {
        for args in [&["show", id.as_str()][..], &["list"], &["status"]] {
            if stale {
                fs::remove_file(&manifest).expect("manifest");
            }
            let (log, value) = observed_with(&s.0, args, &[]);
            assert!(log.is_empty(), "{args:?} (stale: {stale}): {log:#?}");
            assert_eq!(value["ok"], true, "{args:?}: {value}");
            assert!(manifest.is_file(), "{args:?} left the cache bound");
        }
    }
}

/// One command run in `root` with the logging `git` on `PATH`: the git
/// calls it made, its envelope and whether it exited 0. Nothing asserted.
fn run_at(dir: &Path, root: &Path, args: &[&str]) -> (Vec<String>, serde_json::Value, bool) {
    let log = dir.join("spawns.log");
    fs::write(&log, "").expect("log");
    let path = format!(
        "{}:{}",
        dir.join("shim").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = isolated(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("--root")
        .arg(root)
        .args(args)
        .arg("--json")
        .env("PATH", path)
        .env("SPAWN_LOG", &log)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("XDG_DATA_HOME", dir.join(".local/share"))
        .env("CODEX_HOME", dir.join(".codex"))
        .output()
        .expect("run mdkg");
    let value: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)));
    let log = fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(String::from)
        .collect();
    (log, value, out.status.success())
}

const LAG_GOAL: &str = "goal-01920000-0000-7000-8000-0000000000a1";
const LAG_TASK: &str = "task-01920000-0000-7000-8000-0000000000a2";

/// A checkout-mode repository of `init`'s with a registered graph checkout
/// (`install`), a candidate worktree `.worktrees/cand` made from its first
/// commit, and then a goal and its task committed in the graph checkout
/// only: the candidate's `.mdkg` lags the graph's authority. `work` is
/// `init --work`'s value.
fn setup_lagging_candidate(work: &str) -> (Scratch, PathBuf, PathBuf, PathBuf) {
    let s = setup_in("sha1");
    let repo = s.0.join("repo");
    fs::remove_dir_all(&repo).expect("fixture");
    fs::create_dir_all(&repo).expect("repo");
    let mdkg = |args: &[&str]| {
        let out = isolated(
            Command::new(env!("CARGO_BIN_EXE_mdkg"))
                .arg("--root")
                .arg(&repo),
        )
        .args(args)
        .arg("--json")
        .env("HOME", &s.0)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("mdkg");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    };
    let git = |dir: &Path, args: &[&str]| {
        let ok = isolated(Command::new("git").arg("-C").arg(dir).args(args))
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    };
    common::test_git::init(&repo, "main");
    mdkg(&["init", "--work", work]);
    git(&repo, &["add", ".mdkg"]);
    git(&repo, &["commit", "-q", "-m", "graph"]);
    mdkg(&["install"]);
    let graph = repo.join(".worktrees/graph");
    assert!(graph.join(".mdkg").is_dir(), "a graph checkout");
    let cand = repo.join(".worktrees/cand");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "cand",
            ".worktrees/cand",
            "main",
        ],
    );
    fs::create_dir_all(graph.join(".mdkg/work")).expect("work folder");
    fs::write(
        graph.join(".mdkg/work/goal-ship.md"),
        format!(
            "---\nid: {LAG_GOAL}\ntype: goal\ntitle: Ship\nstatus: todo\ngoal_state: active\n\
             goal_condition: Done\nscope_refs: [{LAG_TASK}]\ncreated: 2026-11-14T00:00:00.000Z\n\
             updated: 2026-11-14T00:00:00.000Z\n---\n# Objective\n\nShip.\n"
        ),
    )
    .expect("goal");
    // Machine-local work lives in the store folder every checkout reads,
    // uncommitted; shared work is committed with the goal.
    let task_dir = if work == "local" {
        repo.join(".git/mdkg/work/root")
    } else {
        graph.join(".mdkg/work")
    };
    fs::create_dir_all(&task_dir).expect("task folder");
    fs::write(
        task_dir.join("task-ship.md"),
        format!(
            "---\nid: {LAG_TASK}\ntype: task\ntitle: Ship it\nstatus: todo\npriority: 1\n\
             created: 2026-11-14T00:00:00.000Z\nupdated: 2026-11-14T00:00:00.000Z\n---\n\
             # Overview\n\nShip it.\n"
        ),
    )
    .expect("task");
    git(&graph, &["add", ".mdkg"]);
    git(&graph, &["commit", "-q", "-m", "goal"]);
    assert!(
        !cand.join(".mdkg/work/goal-ship.md").exists(),
        "the candidate lags"
    );
    (s, repo, graph, cand)
}

/// A candidate worktree that hasn't merged the graph's newest commit gets
/// the same `goal next` and `goal current` as the graph checkout: both
/// read the authority's commit, in-process, starting no git, and say so.
/// `--from-worktree` reads the candidate's own lagging graph instead.
#[test]
fn goal_reads_answer_from_the_graph_authority_in_a_lagging_worktree() {
    // Work committed with the graph, so a branch's copy can lag.
    let (s, _repo, graph, cand) = setup_lagging_candidate("shared");
    for root in [&cand, &graph] {
        let (log, next, ok) = run_at(&s.0, root, &["--as", "w1", "goal", "next", LAG_GOAL]);
        assert!(ok, "{root:?}: {next}");
        assert!(log.is_empty(), "{root:?} started git:\n{}", log.join("\n"));
        assert_eq!(next["data"]["node"]["id"], LAG_TASK, "{root:?}: {next}");
        assert_eq!(next["data"]["source"]["read"], "graph", "{next}");
        let from = next["data"]["source"]["from"].as_str().expect("from");
        assert!(from.starts_with("checkout:worktrees/graph/HEAD@"), "{from}");
        // The node's path is the graph root's, as a worktree read gives it.
        assert_eq!(
            next["data"]["node"]["path"], ".mdkg/work/task-ship.md",
            "{next}"
        );

        let (log, current, ok) = run_at(&s.0, root, &["--as", "w1", "goal", "current"]);
        assert!(ok, "{root:?}: {current}");
        assert!(log.is_empty(), "{root:?} started git:\n{}", log.join("\n"));
        assert_eq!(current["data"]["goal"]["id"], LAG_GOAL, "{current}");
        assert_eq!(current["data"]["goals"][0]["next"]["id"], LAG_TASK);
        assert_eq!(current["data"]["source"]["read"], "graph", "{current}");
    }

    // The candidate's own graph has no goal yet.
    let (_, current, ok) = run_at(
        &s.0,
        &cand,
        &["--as", "w1", "goal", "current", "--from-worktree"],
    );
    assert!(ok, "{current}");
    assert!(current["data"].get("goal").is_none(), "{current}");
    assert_eq!(current["data"]["source"]["read"], "worktree", "{current}");
    assert!(current["data"]["source"].get("from").is_none(), "{current}");
    let (_, next, ok) = run_at(
        &s.0,
        &cand,
        &["--as", "w1", "goal", "next", LAG_GOAL, "--from-worktree"],
    );
    assert!(!ok, "the lagging worktree has no such goal: {next}");
}

/// Machine-local work (`init --work local`): the work nodes live in one
/// store folder every checkout reads, but goals are committed. A lagging
/// candidate still reads the goal at the authority's commit, with the
/// store's task in its scope, and starts no git.
#[test]
fn goal_reads_of_machine_local_work_take_goals_from_the_graph_authority() {
    let (s, _repo, graph, cand) = setup_lagging_candidate("local");
    for root in [&cand, &graph] {
        let (log, next, ok) = run_at(&s.0, root, &["--as", "w1", "goal", "next", LAG_GOAL]);
        assert!(ok, "{root:?}: {next}");
        assert!(log.is_empty(), "{root:?} started git:\n{}", log.join("\n"));
        assert_eq!(next["data"]["node"]["id"], LAG_TASK, "{root:?}: {next}");
        assert_eq!(next["data"]["source"]["read"], "graph", "{next}");
        let (log, current, ok) = run_at(&s.0, root, &["--as", "w1", "goal", "current"]);
        assert!(ok, "{root:?}: {current}");
        assert!(log.is_empty(), "{root:?} started git:\n{}", log.join("\n"));
        assert_eq!(current["data"]["goal"]["id"], LAG_GOAL, "{current}");
        assert_eq!(current["data"]["goals"][0]["next"]["id"], LAG_TASK);
    }
    // The candidate's own commit has no goal yet.
    let (_, current, ok) = run_at(
        &s.0,
        &cand,
        &["--as", "w1", "goal", "current", "--from-worktree"],
    );
    assert!(ok, "{current}");
    assert!(current["data"].get("goal").is_none(), "{current}");
}

/// An authority that can't be read fails `goal current` as it fails
/// `goal next`, naming `--from-worktree`: the worktree's graph is never a
/// quiet fallback.
#[test]
fn goal_reads_fail_when_the_graph_authority_cannot_be_read() {
    let (s, _repo, graph, cand) = setup_lagging_candidate("shared");
    fs::remove_dir_all(&graph).expect("drop the graph checkout");
    for args in [
        &["--as", "w1", "goal", "current"][..],
        &["--as", "w1", "goal", "next", LAG_GOAL][..],
    ] {
        let (_, out, ok) = run_at(&s.0, &cand, args);
        assert!(!ok, "{args:?}: {out}");
        assert!(out["data"].get("source").is_none(), "{out}");
        let hint = out["diagnostics"][0]["hint"].as_str().unwrap_or_default();
        assert!(hint.contains("--from-worktree"), "{out}");
    }
}

/// In ref mode the graph ref is the only graph: goal reads name it as
/// their source, and `--from-worktree` is refused.
#[test]
fn ref_mode_goal_reads_name_the_graph_ref_and_refuse_from_worktree() {
    let s = setup_ref_mode();
    let repo = s.0.join("repo");
    let (_, current, ok) = run_at(&s.0, &repo, &["--as", "w1", "goal", "current"]);
    assert!(ok, "{current}");
    assert_eq!(current["data"]["source"]["read"], "graph", "{current}");
    let from = current["data"]["source"]["from"].as_str().expect("from");
    assert!(from.starts_with("graph:refs/heads/mdkg-graph@"), "{from}");
    let (_, refused, ok) = run_at(
        &s.0,
        &repo,
        &["--as", "w1", "goal", "current", "--from-worktree"],
    );
    assert!(!ok, "{refused}");
    assert_eq!(
        refused["diagnostics"][0]["code"], "usage.invalid_arguments",
        "{refused}"
    );
}

/// Parking a session's leases at its wait for review reads only the
/// session's own worktree (LEASEPARKSCAN R1): a repository with many
/// worktrees adds no git process, and none runs in another worktree.
/// Judging every worktree started a `git status` and a `git ls-files` in
/// each, on every handoff. A path the session deleted and committed is
/// judged there too, never in a worktree that still has it (review 1 F2).
#[test]
fn parking_a_sessions_leases_reads_only_its_own_worktree() {
    const WORKTREES: usize = 40;
    let s = setup();
    let repo = s.0.join("parking");
    fs::create_dir_all(repo.join("src")).expect("src");
    let mdkg = |args: &[&str], session: Option<&str>, log: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd)
            .current_dir(&repo)
            .args(["--as", if session.is_some() { "w" } else { "svc" }])
            .args(args)
            .arg("--json")
            .env("HOME", &s.0)
            .env("XDG_CONFIG_HOME", s.0.join(".config"))
            .env("XDG_DATA_HOME", s.0.join(".local/share"))
            .env("CODEX_HOME", s.0.join(".codex"))
            .env_remove("MDKG_SESSION");
        if let Some(id) = session {
            cmd.env("MDKG_SESSION", id);
        }
        if let Some(log) = log {
            cmd.env("SPAWN_LOG", log).env(
                "PATH",
                format!(
                    "{}:{}",
                    s.0.join("shim").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        }
        let out = cmd.output().expect("run mdkg");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"));
        assert_eq!(v["ok"], true, "{args:?}: {v}");
        v["data"].clone()
    };
    common::test_git::init(&repo, "main");
    mdkg(
        &["init", "--graph-only", "--work", "local", "--no-gitignore"],
        None,
        None,
    );
    fs::write(repo.join("src/a.rs"), "a\n").expect("a");
    fs::write(repo.join("src/gone.rs"), "gone\n").expect("gone");
    fixture_git(&repo, &["add", "-A"]);
    fixture_git(&repo, &["commit", "-q", "-m", "start"]);
    let worktrees: Vec<PathBuf> = (0..WORKTREES)
        .map(|i| s.0.join(format!("wt-{i}")))
        .collect();
    for (i, wt) in worktrees.iter().enumerate() {
        let path = wt.to_str().expect("utf-8");
        fixture_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("w{i}"),
                path,
                "main",
            ],
        );
    }

    mdkg(
        &["session", "boot", "--boot-id", "b", "--pid", "100"],
        None,
        None,
    );
    let opened = mdkg(
        &[
            "session",
            "open",
            "--incarnation",
            "1",
            "--key",
            "w1",
            "--type",
            "worker",
        ],
        None,
        None,
    );
    let id = opened["session"]["session"]
        .as_str()
        .expect("id")
        .to_owned();
    for args in [
        &["--to", "starting", "--key", "l1"][..],
        &[
            "--to",
            "running",
            "--turn",
            "1",
            "--pid",
            "4242",
            "--pid-start",
            "1794850000",
            "--boot-id",
            "b",
        ],
    ] {
        let mut all = vec!["session", "transition", id.as_str()];
        all.extend(args);
        all.extend(["--incarnation", "1"]);
        mdkg(&all, None, None);
    }
    mdkg(&["claim", "src/a.rs"], Some(&id), None);
    mdkg(&["claim", "src/gone.rs"], Some(&id), None);
    fs::write(repo.join("src/a.rs"), "a2\n").expect("a2");
    fixture_git(&repo, &["rm", "-q", "src/gone.rs"]);
    fixture_git(&repo, &["commit", "-q", "-am", "a, and gone.rs deleted"]);

    let log = s.0.join("parking.log");
    fs::write(&log, "").expect("log");
    let cwd = repo.to_str().expect("utf-8");
    let waiting = mdkg(
        &[
            "session",
            "transition",
            &id,
            "--to",
            "waiting",
            "--reason",
            "review",
            "--cwd",
            cwd,
            "--incarnation",
            "1",
        ],
        None,
        Some(&log),
    );
    assert_eq!(
        waiting["released"].as_array().map(Vec::len),
        Some(2),
        "the committed, clean leases are parked, the deleted path's too: {waiting}"
    );
    let calls: Vec<String> = fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(String::from)
        .collect();
    for wt in &worktrees {
        let wt = wt.to_str().expect("utf-8");
        let elsewhere: Vec<&String> = calls
            .iter()
            .filter(|c| c.split(' ').any(|a| a == wt))
            .collect();
        assert!(elsewhere.is_empty(), "read {wt}: {elsewhere:?}");
    }
    // The session's own worktree only: its changed paths, the strict
    // read (status and ls-files), the reflog and the commit's paths, with
    // room for the checks `Repo::open` makes.
    let status = calls.iter().filter(|c| c.contains(" status ")).count();
    assert!(status <= 2, "{status} git status:\n{}", calls.join("\n"));
    assert!(
        calls.len() <= 10,
        "{} git processes with {WORKTREES} worktrees:\n{}",
        calls.len(),
        calls.join("\n")
    );
}

#[test]
fn goal_pause_with_ignorecase_matches_non_folding_spawn_budget() {
    let run_case = |ignorecase: &str| {
        let s = setup();
        let repo = s.0.join("repo");
        fs::remove_dir_all(repo.join(".mdkg")).expect("clear 0.6 graph");
        fs::create_dir_all(repo.join(".mdkg/work")).expect("work dir");
        let goal_id = "goal-01920000-0000-7000-8000-0000000000c1";
        let task_id = "task-01930000-0000-7000-8000-0000000000c1";
        fs::write(
            repo.join(".mdkg/config.json"),
            serde_json::json!({
                "schema_version": 3,
                "format_version": "0.7",
                "graph_id": SCALE_GRAPH,
                "work": {"location": "git"},
                "coordination": {"messages": {"ack_grace_days": 7}}
            })
            .to_string(),
        )
        .expect("config");
        fs::write(repo.join(".gitignore"), ".mdkg/index/\n.worktrees/\n").expect("gitignore");
        fs::write(
            repo.join(".mdkg/work/task-parity.md"),
            format!(
                "---\nid: {task_id}\ntype: task\ntitle: Parity task\nstatus: todo\n\
                 priority: 2\ncreated: 2026-11-01T00:00:00.000Z\n\
                 updated: 2026-11-12T00:00:00.000Z\n---\n# Requirements\nParity check.\n"
            ),
        )
        .expect("task");
        fs::write(
            repo.join(".mdkg/work/goal-parity.md"),
            format!(
                "---\nid: {goal_id}\ntype: goal\ntitle: Parity goal\nstatus: todo\n\
                 goal_state: active\ngoal_condition: Done\nscope_refs: [{task_id}]\n\
                 created: 2026-11-01T00:00:00.000Z\nupdated: 2026-11-12T00:00:00.000Z\n---\n\
                 # Objective\nVerify ignorecase spawn parity.\n"
            ),
        )
        .expect("goal");
        fixture_git(&repo, &["add", "-A"]);
        fixture_git(&repo, &["commit", "-q", "-m", "format 0.7 goal"]);
        fixture_git(&repo, &["config", "core.ignorecase", ignorecase]);
        calls(&s.0, &["--as", "agent-a", "goal", "pause", goal_id])
    };
    let case_sensitive = run_case("false");
    let case_folding = run_case("true");
    assert_eq!(
        case_folding.len(),
        case_sensitive.len(),
        "core.ignorecase=true spawned {} git processes vs {} for false:\ntrue:\n{}\nfalse:\n{}",
        case_folding.len(),
        case_sensitive.len(),
        case_folding.join("\n"),
        case_sensitive.join("\n"),
    );
    assert!(
        case_folding.len() <= 16,
        "goal pause with core.ignorecase=true exceeded budget 16 ({}):\n{}",
        case_folding.len(),
        case_folding.join("\n"),
    );
    let for_each_ref = case_folding
        .iter()
        .filter(|c| c.contains(" for-each-ref "))
        .count();
    assert_eq!(
        for_each_ref,
        2,
        "expected 1 for-each-ref per ready_to_write (2 total), got {for_each_ref}:\n{}",
        case_folding.join("\n"),
    );
}
