//! The git adapter's host side (P2CLI-HOST-B): git's own `pre-commit`,
//! `pre-merge-commit`, `pre-push`, `post-commit` and
//! `reference-transaction` hooks call `mdkg hooks run --harness git
//! --native <hook> [-- <git's arguments>]`. This reads git's input and the
//! process's environment, runs the kernel's git hook
//! ([`mdkg_api::hook::git`]) and prints its answer. [`Edge`] is this
//! binary as the hooks' host: what the kernel doesn't read itself.

use std::io::{BufRead as _, Read as _};
use std::path::Path;

use mdkg_api::GraphError;
use mdkg_api::graph_ref::Authority;
use mdkg_api::hook::event::EventName;
use mdkg_api::hook::git::{self as kernel, Pinned};
use mdkg_api::hook::live::{self, Budget};
use mdkg_api::hook::mail::printable;
use mdkg_api::leases::inputs::Inputs;
use mdkg_api::leases::repo::Repo;
use mdkg_api::store::Store;

/// The most of pre-push's input read: a line per ref pushed.
const INPUT_MAX: u64 = 1 << 20;

/// Runs a git hook through the kernel's rules, printing its answer on
/// stderr; its exit code.
pub fn run(root: Option<&Path>, actor: Option<String>, name: &str, args: &[String]) -> u8 {
    let Some(event) = kernel::native(name) else {
        eprintln!(
            "mdkg routes no git hook named {}; nothing ran",
            printable(name)
        );
        return 0;
    };
    // git's input is read whole first, so git never blocks writing it:
    // reference-transaction's every line, pre-push's up to the cap.
    let mut lines = Vec::new();
    let mut input = String::new();
    let mut whole = true;
    if event == EventName::GitReferenceTransaction {
        lines = std::io::stdin()
            .lock()
            .lines()
            .map_while(Result::ok)
            .collect();
    } else if event == EventName::GitPrePush {
        let read = std::io::stdin()
            .take(INPUT_MAX + 1)
            .read_to_string(&mut input);
        whole = read.is_ok() && input.len() as u64 <= INPUT_MAX;
    }
    let env = |k: &str| std::env::var(k).ok();
    let (text, code) = kernel::run(
        &Edge,
        &kernel::Invocation {
            event,
            name,
            args,
            root,
            actor,
            caller_actor: crate::caller().actor.clone(),
            input: &input,
            whole,
            lines: &lines,
            cwd: std::env::current_dir().ok(),
            var: &env,
            vars: &|| std::env::vars().collect(),
        },
    );
    eprint!("{text}");
    code
}

/// This binary as the hooks' host: the repository opened with the CLI's
/// git config files and merge driver, its lease inputs and clock, and the
/// launcher's records (identity capture, agent definitions).
#[derive(Debug, Clone, Copy)]
pub struct Edge;

impl live::Host for Edge {
    fn open(&self, root: &Path) -> Result<Repo, GraphError> {
        crate::coord::Repo::open(root).map(|r| r.inner)
    }
    fn store(&self, repo: &Repo) -> Result<Store, GraphError> {
        let store = repo.store_with_ttl(crate::coord::ttl_ms())?;
        crate::coord::upgraded(&store);
        Ok(store)
    }
    fn inputs(&self, actor: Option<String>) -> Inputs {
        crate::coord::lease_inputs(actor)
    }
    fn clock(&self) -> fn() -> u64 {
        crate::coord::now_ms
    }
    /// The machine profile's setting, read at the CLI's edge (1a04 review
    /// V2 F11).
    fn budget(&self) -> Result<Budget, String> {
        mdkg_api::host::checkout_budget(|name| std::env::var_os(name))
    }
    fn wake_kinds(&self, root: &Path, actor: &str) -> Result<Option<Vec<String>>, String> {
        mdkg_run::orchestration::agent::committed_wake_kinds(root, actor).map_err(|e| e.message)
    }
}

impl kernel::Host for Edge {
    fn capture(&self, root: &Path, cwd: &Path, authority: Option<Authority>) -> Pinned {
        match authority {
            None => mdkg_run::identity::capture_for_cwd(root, cwd),
            Some(authority) => mdkg_run::identity::capture_with(root, cwd, authority),
        }
    }
    fn agents(&self, authority: &Authority) -> Result<serde_json::Value, mdkg_session::RunError> {
        mdkg_run::orchestration::agent::authority_config(authority)
    }
    fn release_after_commit(&self, root: &Path, actor: &str) -> Result<Vec<String>, GraphError> {
        crate::coord::release_after_commit(root, actor)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use mdkg_api::hook::event::{GitCall, GitVerb};
    use mdkg_api::hook::git::{LazyPin, pin, protect, protected};
    use mdkg_api::hook::rules::{self, Rule};

    use super::*;

    fn rule() -> Rule {
        rules::defaults()
            .into_iter()
            .find(|r| r.id == "git.protect")
            .expect("rule")
    }

    fn push(branches: &[&str]) -> GitCall {
        GitCall {
            verb: GitVerb::Push,
            remote: Some("origin".into()),
            branches: branches.iter().map(|b| b.to_string()).collect(),
            ..GitCall::default()
        }
    }

    /// #11244: an authority that can't be read protects every branch,
    /// one segment or several, end to end through `protected`.
    #[test]
    fn an_unreadable_authority_refuses_every_push() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-protect-unreadable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "core.hooksPath=/dev/null", "-c", "init.templateDir="])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        // Ref mode, with the graph ref gone: the authority can't be read.
        git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
        let p = protected(&Edge, &dir, "lane-a", &pin(&Edge, &dir, &dir));
        std::fs::remove_dir_all(&dir).ok();
        assert!(p.contains(&"**".to_string()), "{p:?}");
        let r = rule();
        for b in ["main", "release", "release/x", "deploy/prod/eu"] {
            let got = protect(&r, &push(&[b]), &["feat"], &p, None).expect("refused");
            assert_eq!(got.2, "hook.git_protect.denied", "{b}");
        }
    }

    /// A ref-mode repository whose graph ref holds `config` at
    /// `.mdkg/config.json`; [`advance`] moves the ref to another config.
    fn ref_repo(config: &str) -> (Scratch, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mdkg-pin-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp");
        let top = dir.canonicalize().expect("canonical");
        sh(&top, &["init", "-q", "-b", "main"]);
        std::fs::write(top.join("code.txt"), "code\n").expect("code");
        sh(&top, &["add", "."]);
        sh(&top, &["commit", "-qm", "code"]);
        sh(&top, &["config", "mdkg.graph.ref", "mdkg-graph"]);
        sh(
            &top,
            &["config", &format!("mdkg.graph.{PIN_ID}.ref"), "mdkg-graph"],
        );
        advance(&top, config);
        (Scratch(dir), top)
    }

    const PIN_ID: &str = "0192f3a0-0000-7000-8000-00000000b1d5";

    /// Points the graph ref at a new commit holding `agents` as the
    /// config's `agents`, written with plumbing (no checkout).
    fn advance(top: &Path, agents: &str) {
        let config = format!(
            r#"{{"schema_version":3,"format_version":"0.7","graph_id":"{PIN_ID}","agents":{agents}}}"#
        );
        let path = top.join(".git/pin-config.json");
        std::fs::write(&path, config).expect("config");
        let blob = sh(top, &["hash-object", "-w", path.to_str().expect("utf8")]);
        let mdkg = run_input(
            top,
            &["mktree"],
            &format!("100644 blob {blob}\tconfig.json\n"),
        );
        let root = run_input(top, &["mktree"], &format!("040000 tree {mdkg}\t.mdkg\n"));
        let commit = sh(top, &["commit-tree", &root, "-m", "graph"]);
        sh(top, &["update-ref", "refs/heads/mdkg-graph", &commit]);
    }

    fn run_input(top: &Path, args: &[&str], input: &str) -> String {
        use std::io::Write as _;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(top)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("git");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write");
        let out = child.wait_with_output().expect("wait");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// #6945: a hook keeps the identity it captured first. Advancing the
    /// graph ref between two reads, so the worktree maps to someone else
    /// and the agent's protect list changes, changes neither the pinned
    /// actor nor the list `git.protect` reads; a fresh capture sees both.
    #[test]
    fn a_hook_keeps_its_pinned_identity_when_the_graph_ref_moves() {
        let (_dir, top) = ref_repo("{}");
        let cfg = |who: &str, protect: &str| {
            format!(
                r#"{{"{who}":{{"cwd":"{}","protect":["{protect}"]}}}}"#,
                top.display()
            )
        };
        advance(&top, &cfg("alice", "release"));
        let lazy = LazyPin::new(&Edge, &top, &top);
        let first = lazy.get().as_ref().expect("identity").actor.clone();
        assert_eq!(first.as_deref(), Some("alice"));
        let pinned = lazy.get();
        assert!(
            protected(&Edge, &top, "alice", pinned)
                .iter()
                .any(|b| b == "release")
        );
        advance(&top, &cfg("bob", "hotfix"));
        assert_eq!(
            lazy.get().as_ref().expect("identity").actor.as_deref(),
            Some("alice"),
            "the second read keeps the first capture"
        );
        let list = protected(&Edge, &top, "alice", lazy.get());
        assert!(list.iter().any(|b| b == "release"), "{list:?}");
        assert!(!list.iter().any(|b| b == "hotfix"), "{list:?}");
        let fresh = pin(&Edge, &top, &top);
        assert_eq!(fresh.as_ref().expect("fresh").actor.as_deref(), Some("bob"));
        assert!(
            protected(&Edge, &top, "bob", &fresh)
                .iter()
                .any(|b| b == "hotfix")
        );
    }

    /// A throwaway folder, removed when dropped.
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn sh(top: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(top)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_DIR")
            .output()
            .expect("git");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}
