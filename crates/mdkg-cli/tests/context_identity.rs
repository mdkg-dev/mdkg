//! `mdkg context`'s graph commits take the committer from the user's own
//! Git config, as `git` reads it: `~/.gitconfig`, the XDG one, or the file
//! `$GIT_CONFIG_GLOBAL` names, with no `user.name`/`user.email` in the
//! repository. Pin, unpin, prune and render, global and scoped, in
//! checkout mode and on a graph ref, over the CLI and MCP; `config set`,
//! and on a graph ref `new` and `done`, likewise. A `/dev/null` global
//! names no global file, so it's refused even with `$HOME`'s identity
//! there (`graph.identity_unset`), as is an identity missing a field.
//! `GIT_COMMITTER_NAME` and `GIT_COMMITTER_EMAIL` come ahead of every file,
//! each on its own; `GIT_AUTHOR_*` selects nothing. On
//! a graph ref, an upstream for the graph branch set only in the global
//! file refuses an MCP pin as it does the CLI's, and Git config given in
//! the environment refuses a pin before it writes.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

mod common;

const A: &str = "dec-01920f4d-0000-7000-8000-0000000000b1";
const B: &str = "dec-01920f4d-0000-7000-8000-0000000000b2";
const C: &str = "dec-01920f4d-0000-7000-8000-0000000000b3";

/// 2026-11-24T12:00:00Z, and the first millisecond of 2026-11-26.
const NOON: &str = "1795521600000";
const TWO_DAYS_ON: &str = "1795651200000";

const GRAPH: &str = "refs/heads/mdkg-graph";
const NAME: &str = "Global Identity";
const EMAIL: &str = "global@example.invalid";

/// Where the user's identity lives. The repository never has one.
#[derive(Clone, Copy, Debug)]
enum Source {
    /// `$HOME/.gitconfig`, with `GIT_CONFIG_GLOBAL` unset.
    Home,
    /// The file `GIT_CONFIG_GLOBAL` names; `$HOME` has no Git config.
    Global,
    /// `$XDG_CONFIG_HOME/git/config` (`$HOME/.config/git/config`), with
    /// `GIT_CONFIG_GLOBAL` unset.
    Xdg,
}

struct Repo {
    dir: common::temp::Root,
    source: Source,
    graph_ref: bool,
}

impl Drop for Repo {
    fn drop(&mut self) {
        self.dir.cleanup();
    }
}

impl Repo {
    fn new(source: Source, graph_ref: bool) -> Self {
        let dir = common::temp::dir("mdkg-context-ident").canonical();
        fs::create_dir_all(dir.join("home")).expect("home");
        let r = Self {
            dir,
            source,
            graph_ref,
        };
        let identity = format!("[user]\n\tname = {NAME}\n\temail = {EMAIL}\n");
        fs::create_dir_all(r.home().join(".config/git")).expect("xdg");
        fs::write(r.identity_file(), identity).expect("identity");
        common::test_git::init_without_identity(&r.repo(), "main", &[]);
        assert_eq!(r.git(&["config", "--local", "--get", "user.name"]), "");
        fs::write(r.repo().join("AGENTS.md"), "# Guide\n\nOwn words.\n").expect("agents");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-q", "-m", "code"]);
        if graph_ref {
            r.git(&["config", "mdkg.graph.ref", GRAPH]);
            r.ok(&["init", "--work", "shared", "--json"], &[]);
            for id in [A, B, C] {
                r.put_on_graph(&format!(".mdkg/design/{id}.md"), Some(&dec(id)));
            }
        } else {
            r.ok(&["init", "--json"], &[]);
            fs::create_dir_all(r.repo().join(".mdkg/design")).expect("design");
            for id in [A, B, C] {
                fs::write(r.repo().join(format!(".mdkg/design/{id}.md")), dec(id)).expect("dec");
            }
            r.git(&["add", "-A"]);
            r.git(&["commit", "-q", "-m", "graph"]);
        }
        // `config set` commits the config as the user: on HEAD in checkout
        // mode; on the graph ref in ref mode, where HEAD stays put.
        let (head, tip) = (r.git(&["rev-parse", "HEAD"]), r.tip());
        r.ok(
            &["config", "set", "projections", r#"["agents-md"]"#, "--json"],
            &[],
        );
        let moved = r.git(&["rev-parse", "HEAD"]) != head;
        assert_eq!(moved, !graph_ref, "{source:?}: HEAD moved: {moved}");
        assert_ne!(r.tip(), tip, "{source:?}: config set committed nothing");
        r.assert_authored(if graph_ref { GRAPH } else { "HEAD" });
        r.assert_committed_by_user();
        r
    }

    /// The file the user's identity is in.
    fn identity_file(&self) -> PathBuf {
        match self.source {
            Source::Home => self.home().join(".gitconfig"),
            Source::Global => self.dir.join("global.gitconfig"),
            Source::Xdg => self.home().join(".config/git/config"),
        }
    }

    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    fn repo(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn isolated<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        let home = self.home();
        common::without_launcher_env(cmd);
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                cmd.env_remove(name);
            }
        }
        cmd.env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("MDKG_NOW_MS", NOON)
            .env_remove("MDKG_ACTOR")
            .env_remove("MDKG_MAIN_REF")
            .env_remove("EMAIL");
        match self.source {
            Source::Home | Source::Xdg => cmd.env_remove("GIT_CONFIG_GLOBAL"),
            Source::Global => cmd.env("GIT_CONFIG_GLOBAL", self.identity_file()),
        }
    }

    fn git_in(&self, index: Option<&Path>, args: &[&str], input: Option<&str>) -> String {
        use std::io::Write as _;
        use std::process::Stdio;
        let mut cmd = Command::new("git");
        self.isolated(&mut cmd)
            .arg("-C")
            .arg(self.repo())
            .args(args);
        if let Some(index) = index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("git");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(input.unwrap_or_default().as_bytes())
            .expect("stdin");
        drop(stdin);
        let out = child.wait_with_output().expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        if args.starts_with(&["config", "--local", "--get"]) {
            let out = self
                .isolated(Command::new("git").arg("-C").arg(self.repo()).args(args))
                .output()
                .expect("git runs");
            return String::from_utf8_lossy(&out.stdout).trim().to_owned();
        }
        self.git_in(None, args, None)
    }

    /// Writes `body` at `rel` on the graph ref (`None` removes it), as a
    /// sync from another clone would.
    fn put_on_graph(&self, rel: &str, body: Option<&str>) {
        let tip = self.git(&["rev-parse", GRAPH]);
        let index = self.dir.join("graph-index");
        self.git_in(Some(&index), &["read-tree", &tip], None);
        match body {
            Some(body) => {
                let blob = self.git_in(None, &["hash-object", "-w", "--stdin"], Some(body));
                let entry = format!("100644,{blob},{rel}");
                self.git_in(
                    Some(&index),
                    &["update-index", "--add", "--cacheinfo", &entry],
                    None,
                );
            }
            None => {
                self.git_in(Some(&index), &["update-index", "--force-remove", rel], None);
            }
        }
        let tree = self.git_in(Some(&index), &["write-tree"], None);
        let commit = self.git(&["commit-tree", &tree, "-p", &tip, "-m", "sync"]);
        self.git(&["update-ref", GRAPH, &commit, &tip]);
    }

    fn run(&self, args: &[&str], vars: &[(&str, &str)]) -> (i32, Value) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        self.isolated(&mut cmd).current_dir(self.repo()).args(args);
        for (k, v) in vars {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("mdkg runs");
        let stdout = String::from_utf8(out.stdout).expect("utf-8");
        (
            out.status.code().unwrap_or(-1),
            serde_json::from_str(&stdout).unwrap_or(Value::Null),
        )
    }

    fn ok(&self, args: &[&str], vars: &[(&str, &str)]) -> Value {
        let (code, out) = self.run(args, vars);
        assert_eq!(code, 0, "{:?} {args:?}: {out}", self.source);
        out
    }

    /// The tip the graph's commits land on: the graph ref, or HEAD.
    fn tip(&self) -> String {
        self.git(&["rev-parse", if self.graph_ref { GRAPH } else { "HEAD" }])
    }

    fn assert_committed_by_user(&self) {
        self.assert_authored(&self.tip());
    }

    fn assert_authored(&self, commit: &str) {
        self.assert_authored_as(commit, &format!("{NAME} <{EMAIL}>"));
    }

    /// `commit` authored and committed by `me` (`Name <email>`).
    fn assert_authored_as(&self, commit: &str, me: &str) {
        let who = self.git(&["log", "-1", "--format=%an <%ae>|%cn <%ce>", commit]);
        assert_eq!(who, format!("{me}|{me}"), "{:?} {commit}", self.source);
    }

    /// Runs `args`, which must commit on the graph's tip as the user.
    fn commits(&self, args: &[&str], vars: &[(&str, &str)]) -> Value {
        self.commits_as(args, vars, &format!("{NAME} <{EMAIL}>"))
    }

    /// Runs `args`, which must commit on the graph's tip as `me`.
    fn commits_as(&self, args: &[&str], vars: &[(&str, &str)], me: &str) -> Value {
        let before = self.tip();
        let out = self.ok(args, vars);
        assert_ne!(
            self.tip(),
            before,
            "{:?} {args:?} committed nothing: {out}",
            self.source
        );
        self.assert_authored_as(&self.tip(), me);
        out
    }

    /// Runs `args`, which must refuse with `code` and write nothing.
    fn refused(&self, args: &[&str], vars: &[(&str, &str)], code: &str) {
        let before = (
            self.tip(),
            self.git(&["rev-parse", "HEAD"]),
            self.git(&["status", "--porcelain"]),
        );
        let (exit, out) = self.run(args, vars);
        assert_ne!(exit, 0, "{:?} {args:?}: {out}", self.source);
        assert_eq!(
            out["diagnostics"][0]["code"], code,
            "{:?} {args:?}: {out}",
            self.source
        );
        let after = (
            self.tip(),
            self.git(&["rev-parse", "HEAD"]),
            self.git(&["status", "--porcelain"]),
        );
        assert_eq!(
            after, before,
            "{:?} {args:?}: a refused write wrote",
            self.source
        );
    }

    /// Drops the committed scoped document, so `render` commits it back.
    fn drop_scoped_doc(&self) {
        let rel = ".mdkg/context/tag-web.md";
        if self.graph_ref {
            self.put_on_graph(rel, None);
        } else {
            self.git(&["rm", "-q", rel]);
            self.git(&["commit", "-q", "-m", "drop tag-web"]);
        }
    }
}

fn dec(id: &str) -> String {
    format!(
        "---\nid: {id}\ntype: dec\ntitle: Rule {id}\nstatus: accepted\ncreated: \
         2026-11-20\nupdated: 2026-11-20\n---\n# Overview\n\nWords.\n"
    )
}

fn pin(id: &str, scope: Option<&str>, lifetime: &[&'static str]) -> Vec<String> {
    let mut args: Vec<String> = ["context", "pin", id, "--by", "orchestrator"]
        .map(str::to_owned)
        .into();
    if let Some(scope) = scope {
        args.extend(["--scope".into(), scope.into()]);
    }
    args.extend(lifetime.iter().map(|s| (*s).to_owned()));
    args.extend(["--as", "orchestrator", "--json"].map(str::to_owned));
    args
}

fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// Every context write commits as the user's configured identity, with no
/// identity in the repository.
fn every_context_write_commits_as(source: Source, graph_ref: bool) {
    let r = Repo::new(source, graph_ref);
    let commits = |r: &Repo, args: &[&str], vars: &[(&str, &str)]| {
        r.commits(args, vars);
    };
    // Global and scoped pins.
    commits(&r, &strs(&pin(A, None, &["--permanent"])), &[]);
    commits(&r, &strs(&pin(B, Some("tag:web"), &["--permanent"])), &[]);
    commits(
        &r,
        &strs(&pin(C, Some("tag:temp"), &["--until", "2026-11-25"])),
        &[],
    );
    // Render, global block and scoped documents: the dropped scoped
    // document is committed back.
    r.drop_scoped_doc();
    commits(
        &r,
        &["context", "render", "--as", "orchestrator", "--json"],
        &[],
    );
    r.ok(&["context", "render", "--check", "--json"], &[]);
    // Prune: C expired.
    commits(
        &r,
        &["context", "prune", "--as", "orchestrator", "--json"],
        &[("MDKG_NOW_MS", TWO_DAYS_ON)],
    );
    // Unpin, scoped and global.
    for id in [B, A] {
        commits(
            &r,
            &["context", "unpin", id, "--as", "orchestrator", "--json"],
            &[("MDKG_NOW_MS", TWO_DAYS_ON)],
        );
    }
}

#[test]
fn checkout_mode_context_writes_take_the_identity_from_home_gitconfig() {
    every_context_write_commits_as(Source::Home, false);
}

#[test]
fn checkout_mode_context_writes_take_the_identity_from_git_config_global() {
    every_context_write_commits_as(Source::Global, false);
}

#[test]
fn graph_ref_context_writes_take_the_identity_from_home_gitconfig() {
    every_context_write_commits_as(Source::Home, true);
}

#[test]
fn graph_ref_context_writes_take_the_identity_from_git_config_global() {
    every_context_write_commits_as(Source::Global, true);
}

#[test]
fn context_writes_take_the_identity_from_the_xdg_config() {
    for graph_ref in [false, true] {
        let r = Repo::new(Source::Xdg, graph_ref);
        r.commits(&strs(&pin(A, None, &["--permanent"])), &[]);
        // An empty XDG_CONFIG_HOME is unset, to git: `$HOME/.config`.
        r.commits(
            &strs(&pin(B, None, &["--permanent"])),
            &[("XDG_CONFIG_HOME", "")],
        );
    }
}

/// On a graph ref, `new` and `done` publish as the user's configured
/// identity too, from each place git reads it.
#[test]
fn graph_ref_new_and_done_take_the_identity_from_the_users_config() {
    for source in [Source::Home, Source::Global, Source::Xdg] {
        let r = Repo::new(source, true);
        r.commits(&["new", "task", "Made by the user", "--json"], &[]);
        // A task with a real body, as a sync would bring it, to finish.
        let task = "task-0192f3a4-0000-7000-8000-00000000c201";
        let body = format!(
            "---\nid: {task}\ntype: task\ntitle: Finish it\nstatus: todo\ncreated: \
             2026-11-20\nupdated: 2026-11-20\n---\n# Overview\n{}",
            common::work_template::retired_task_body()
        );
        r.put_on_graph(&format!(".mdkg/work/{task}.md"), Some(&body));
        r.ok(&["claim", task, "--as", "worker", "--json"], &[]);
        r.commits(&["done", task, "--as", "worker", "--json"], &[]);
    }
}

/// A `/dev/null` global config names no global file, as for `git`: with
/// no identity anywhere else, or with `$HOME`'s identity there, a context
/// write is refused before anything is written.
#[test]
fn a_dev_null_global_is_refused_whatever_home_holds() {
    for (source, graph_ref) in [
        (Source::Global, false),
        (Source::Global, true),
        (Source::Home, false),
        (Source::Home, true),
    ] {
        let r = Repo::new(source, graph_ref);
        r.refused(
            &strs(&pin(A, None, &["--permanent"])),
            &[("GIT_CONFIG_GLOBAL", "/dev/null")],
            "graph.identity_unset",
        );
    }
}

/// The caller's `GIT_COMMITTER_NAME` and `GIT_COMMITTER_EMAIL` come ahead
/// of every config file, each on its own, as for `git`: with a `/dev/null`
/// global and no other identity they alone commit, and one without the
/// other is refused. Explicit empty overrides refuse without falling back
/// to config; `GIT_AUTHOR_*` names git's author, not its committer, and
/// `EMAIL` is ignored (`useConfigOnly`), so neither selects an identity.
#[test]
fn the_environment_committer_comes_ahead_of_the_config() {
    const ENV_NAME: &str = "Env Committer";
    const ENV_EMAIL: &str = "env@example.invalid";
    let author = [
        ("GIT_AUTHOR_NAME", "Env Author"),
        ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
    ];
    for graph_ref in [false, true] {
        let r = Repo::new(Source::Global, graph_ref);
        let hidden = ("GIT_CONFIG_GLOBAL", "/dev/null");
        for vars in [
            &[hidden, author[0], author[1]][..],
            &[hidden, ("GIT_COMMITTER_NAME", ENV_NAME)][..],
            &[hidden, ("GIT_COMMITTER_EMAIL", ENV_EMAIL)][..],
            &[
                hidden,
                ("GIT_COMMITTER_NAME", ""),
                ("GIT_COMMITTER_EMAIL", ENV_EMAIL),
            ][..],
            &[
                hidden,
                ("GIT_COMMITTER_NAME", " ,:;<> "),
                ("GIT_COMMITTER_EMAIL", ENV_EMAIL),
            ][..],
            &[("GIT_COMMITTER_EMAIL", "")][..],
            &[
                hidden,
                ("GIT_COMMITTER_NAME", ENV_NAME),
                ("EMAIL", ENV_EMAIL),
            ][..],
        ] {
            r.refused(
                &strs(&pin(A, None, &["--permanent"])),
                vars,
                "graph.identity_unset",
            );
        }
        r.commits_as(
            &strs(&pin(A, None, &["--permanent"])),
            &[
                hidden,
                ("GIT_COMMITTER_NAME", ENV_NAME),
                ("GIT_COMMITTER_EMAIL", ENV_EMAIL),
            ],
            &format!("{ENV_NAME} <{ENV_EMAIL}>"),
        );
        r.commits_as(
            &strs(&pin(A, Some("tag:jr"), &["--permanent"])),
            &[
                hidden,
                ("GIT_COMMITTER_NAME", "Pat Example Jr."),
                ("GIT_COMMITTER_EMAIL", ENV_EMAIL),
            ],
            &format!("Pat Example Jr. <{ENV_EMAIL}>"),
        );
        r.commits_as(
            &strs(&pin(B, None, &["--permanent"])),
            &[("GIT_COMMITTER_NAME", ENV_NAME), author[0], author[1]],
            &format!("{ENV_NAME} <{EMAIL}>"),
        );
        r.commits_as(
            &strs(&pin(C, None, &["--permanent"])),
            &[("GIT_COMMITTER_EMAIL", ENV_EMAIL)],
            &format!("{NAME} <{ENV_EMAIL}>"),
        );
    }
}

/// On a graph ref, Git config given in the environment
/// (`GIT_CONFIG_PARAMETERS`, or `GIT_CONFIG_COUNT` with its pairs) is
/// refused before anything is written: it could change the graph branch's
/// tracking, which a native commit can't check.
#[test]
fn graph_ref_context_writes_refuse_inline_git_config() {
    let r = Repo::new(Source::Global, true);
    for vars in [
        &[("GIT_CONFIG_PARAMETERS", "'user.name'='Someone Else'")][..],
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "user.name"),
            ("GIT_CONFIG_VALUE_0", "Someone Else"),
        ][..],
    ] {
        let args = pin(A, None, &["--permanent"]);
        r.refused(&strs(&args), vars, "graph.write_invalid");
        let (_, out) = r.run(&strs(&args), vars);
        let message = out["diagnostics"][0]["message"].as_str().unwrap_or("");
        assert!(
            message.contains("inline Git configuration"),
            "{vars:?}: {out}"
        );
    }
}

/// An identity missing its name or email, or with an empty one, is
/// refused, wherever it lives.
#[test]
fn an_identity_missing_a_field_is_refused() {
    for graph_ref in [false, true] {
        let r = Repo::new(Source::Global, graph_ref);
        for body in [
            format!("[user]\n\tname = {NAME}\n"),
            format!("[user]\n\temail = {EMAIL}\n"),
            format!("[user]\n\tname =\n\temail = {EMAIL}\n"),
            format!("[user]\n\tname = {NAME}\n\temail = \"  \"\n"),
        ] {
            fs::write(r.identity_file(), &body).expect("identity");
            r.refused(
                &strs(&pin(A, None, &["--permanent"])),
                &[],
                "graph.identity_unset",
            );
        }
    }
}

/// `mdkg mcp`, started as an agent's launcher starts it, answering one
/// call at a time.
struct Mcp {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Mcp {
    fn start(r: &Repo) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        r.isolated(&mut cmd)
            .current_dir(r.repo())
            .args(["--as", "orchestrator", "mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("mdkg mcp");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The envelope `tool` answers with.
    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let request = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}});
        let stdin = self.child.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{request}").expect("write");
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("a reply");
        let reply: Value = serde_json::from_str(&line).expect("one JSON message");
        let text = reply["result"]["content"]
            .as_array()
            .and_then(|c| c.last())
            .cloned();
        serde_json::from_str(
            text.as_ref()
                .and_then(|c| c["text"].as_str())
                .expect("text"),
        )
        .expect("an envelope")
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// Over MCP, a pin commits as the identity the selected global file holds;
/// on a graph ref, an upstream for the graph branch configured only in that
/// file refuses the next pin, as the CLI's, before anything is written.
#[test]
fn mcp_context_pin_takes_the_global_identity_and_sees_a_global_upstream() {
    for graph_ref in [false, true] {
        let r = Repo::new(Source::Global, graph_ref);
        let mut mcp = Mcp::start(&r);
        let before = r.tip();
        let pinned = |id| serde_json::json!({"id": id, "by": "orchestrator", "permanent": true});
        let out = mcp.call("context_pin", pinned(A));
        assert_eq!(out["ok"], true, "graph_ref={graph_ref}: {out}");
        assert_ne!(r.tip(), before, "graph_ref={graph_ref}: {out}");
        r.assert_committed_by_user();
        if !graph_ref {
            continue;
        }
        let mut global = fs::read_to_string(r.identity_file()).expect("global");
        global.push_str(
            "[branch \"mdkg-graph\"]\n\tremote = origin\n\tmerge = refs/heads/mdkg-graph\n",
        );
        fs::write(r.identity_file(), global).expect("upstream");
        let before = (r.tip(), r.git(&["status", "--porcelain"]));
        let out = mcp.call("context_pin", pinned(B));
        assert_eq!(
            out["ok"], false,
            "an upstream in the global file went unseen: {out}"
        );
        let (code, cli) = r.run(&strs(&pin(B, None, &["--permanent"])), &[]);
        assert_ne!(code, 0, "{cli}");
        assert_eq!(
            out["diagnostics"][0]["code"], cli["diagnostics"][0]["code"],
            "{out} {cli}"
        );
        assert_eq!(
            (r.tip(), r.git(&["status", "--porcelain"])),
            before,
            "{out}"
        );
    }
}
