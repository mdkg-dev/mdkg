//! The `pin.identity` case: the candidate's checkout-mode `context pin`
//! takes the commit identity from the user's own Git config, as `git`
//! reads it, with no `user.*` in the repository. The regression it guards
//! is a pin refused with `graph.identity_unset` when the identity lived
//! only in `~/.gitconfig` or in the file `GIT_CONFIG_GLOBAL` names (the
//! workspace tests are `checkout_mode_context_writes_take_the_identity_*`
//! and `a_dev_null_global_is_refused_whatever_home_holds` in
//! crates/mdkg-cli/tests/context_identity.rs; this runs the same contract
//! against the candidate binary itself).
//!
//! Each sub-case gets a fresh repository in a disposable sandbox, with a
//! cleared environment (`GIT_CONFIG_NOSYSTEM=1`, no other `GIT_*`):
//!
//! - (i) the identity only in `$HOME/.gitconfig`, `GIT_CONFIG_GLOBAL`
//!   unset: the pin commits, authored and committed by that identity;
//! - (ii) the identity only in the file `GIT_CONFIG_GLOBAL` names, with an
//!   empty `$HOME`: likewise;
//! - (iii) `GIT_CONFIG_GLOBAL=/dev/null` with `$HOME`'s identity there:
//!   refused with `graph.identity_unset`, HEAD unchanged, nothing written.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use mdkg_session::bounded::run_bounded;

use serde_json::Value;

use crate::leaks::mcp::Sandbox;

const DEC: &str = "dec-0192f3a4-0000-7000-8000-00000000d001";
const NAME: &str = "Release Gate Probe";
const EMAIL: &str = "release-gate-probe@example.invalid";
/// The setup commits' identity, given on the command line (`-c`), so the
/// repository's own config never holds one.
const SETUP: [&str; 4] = [
    "-c",
    "user.name=Release Gate Setup",
    "-c",
    "user.email=release-gate-setup@example.invalid",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sub {
    Home,
    Global,
    DevNull,
}

impl Sub {
    fn label(self) -> &'static str {
        match self {
            Sub::Home => "(i) identity in HOME/.gitconfig",
            Sub::Global => "(ii) identity in GIT_CONFIG_GLOBAL, empty HOME",
            Sub::DevNull => "(iii) GIT_CONFIG_GLOBAL=/dev/null",
        }
    }
}

struct Probe<'a> {
    sandbox: Sandbox,
    candidate: &'a Path,
    home: PathBuf,
    empty: PathBuf,
    global: PathBuf,
    timeout: Duration,
}

/// Runs the three sub-cases against `candidate`; the first failure is the
/// answer.
pub fn probe(candidate: &Path, path: &OsStr, timeout: Duration) -> Result<(), String> {
    let io = |e: std::io::Error| format!("sandbox: {e}");
    let sandbox = Sandbox::new(path).map_err(io)?;
    let home = sandbox.mkdir("home").map_err(io)?;
    let empty = sandbox.mkdir("empty-home").map_err(io)?;
    let global = sandbox.dir().join("global.gitconfig");
    let identity = format!("[user]\n\tname = {NAME}\n\temail = {EMAIL}\n");
    std::fs::write(home.join(".gitconfig"), &identity).map_err(io)?;
    std::fs::write(&global, &identity).map_err(io)?;
    let probe = Probe {
        sandbox,
        candidate,
        home,
        empty,
        global,
        timeout,
    };
    for sub in [Sub::Home, Sub::Global, Sub::DevNull] {
        probe
            .case(sub)
            .map_err(|why| format!("sub-case {}: {why}", sub.label()))?;
    }
    Ok(())
}

impl Probe<'_> {
    /// `program` as the sub-case runs it; `setup` gives (iii) the HOME
    /// identity, so only its pin sees `/dev/null`.
    fn command(&self, program: &OsStr, sub: Sub, setup: bool) -> Command {
        match sub {
            Sub::Home => self.sandbox.command(program, &self.home),
            Sub::DevNull if setup => self.sandbox.command(program, &self.home),
            Sub::DevNull => {
                let mut c = self.sandbox.command(program, &self.home);
                c.env("GIT_CONFIG_GLOBAL", "/dev/null");
                c
            }
            Sub::Global => {
                let mut c = self.sandbox.command(program, &self.empty);
                c.env("GIT_CONFIG_GLOBAL", &self.global);
                c
            }
        }
    }

    /// A read-only or setup `git` in `repo`, which must succeed: its
    /// output, trimmed.
    fn git(&self, repo: &Path, args: &[&str]) -> Result<String, String> {
        let (code, out, err) = self.git_status(repo, args)?;
        if code != 0 {
            return Err(format!(
                "git {}: exit {code}: {}",
                args.join(" "),
                err.trim()
            ));
        }
        Ok(out.trim().to_owned())
    }

    fn git_status(&self, repo: &Path, args: &[&str]) -> Result<(i32, String, String), String> {
        let mut git = self.sandbox.command("git", &self.empty);
        git.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("-C")
            .arg(repo)
            .args(args);
        run(&mut git, "git", self.timeout)
    }

    /// The candidate with `args` in `repo`: its exit code and its JSON.
    fn mdkg(
        &self,
        repo: &Path,
        sub: Sub,
        setup: bool,
        args: &[&str],
    ) -> Result<(i32, Value), String> {
        let mut c = self.command(self.candidate.as_os_str(), sub, setup);
        c.current_dir(repo).args(args);
        let (code, out, _) = run(&mut c, "the candidate", self.timeout)?;
        Ok((code, serde_json::from_str(&out).unwrap_or(Value::Null)))
    }

    fn setup_ok(&self, repo: &Path, sub: Sub, args: &[&str]) -> Result<(), String> {
        let (code, out) = self.mdkg(repo, sub, true, args)?;
        if code != 0 {
            return Err(format!(
                "setup `{}` exited {code}: {}",
                args.join(" "),
                diagnostic(&out)
            ));
        }
        Ok(())
    }

    /// A checkout-mode graph with one decision, its config committed by the
    /// sub-case's user, and no identity in the repository.
    fn repository(&self, sub: Sub) -> Result<PathBuf, String> {
        let name = match sub {
            Sub::Home => "case-i",
            Sub::Global => "case-ii",
            Sub::DevNull => "case-iii",
        };
        let repo = self.sandbox.dir().join(name);
        std::fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
        self.git(&repo, &["init", "-q", "-b", "main"])?;
        std::fs::write(repo.join("AGENTS.md"), "# Guide\n\nOwn words.\n")
            .map_err(|e| e.to_string())?;
        self.git(&repo, &["add", "AGENTS.md"])?;
        self.git(
            &repo,
            &[
                SETUP[0], SETUP[1], SETUP[2], SETUP[3], "commit", "-q", "-m", "code",
            ],
        )?;
        self.setup_ok(&repo, sub, &["init", "--json"])?;
        let dec = format!(
            "---\nid: {DEC}\ntype: dec\ntitle: Probe rule\nstatus: accepted\ncreated: \
             2026-11-20\nupdated: 2026-11-20\n---\n# Overview\n\nWords.\n"
        );
        std::fs::create_dir_all(repo.join(".mdkg/design")).map_err(|e| e.to_string())?;
        std::fs::write(repo.join(format!(".mdkg/design/{DEC}.md")), dec)
            .map_err(|e| e.to_string())?;
        self.git(&repo, &["add", "-A"])?;
        self.git(
            &repo,
            &[
                SETUP[0], SETUP[1], SETUP[2], SETUP[3], "commit", "-q", "-m", "graph",
            ],
        )?;
        self.setup_ok(
            &repo,
            sub,
            &["config", "set", "projections", r#"["agents-md"]"#, "--json"],
        )?;
        for key in ["user.name", "user.email"] {
            let (code, out, _) = self.git_status(&repo, &["config", "--local", "--get", key])?;
            match code {
                1 => {}
                0 => {
                    return Err(format!(
                        "the repository's own config sets {key}: {}",
                        out.trim()
                    ));
                }
                _ => {
                    return Err(format!(
                        "could not check repository-local {key} (exit {code})"
                    ));
                }
            }
        }
        Ok(repo)
    }

    fn decision_pins(&self, repo: &Path, revision: &str) -> Result<Vec<Value>, String> {
        let blob = format!("{revision}:.mdkg/config.json");
        let text = self.git(repo, &["show", &blob])?;
        let config = crate::strict_json::parse(&text)
            .map_err(|e| format!("read committed graph config: {e}"))?;
        match config.pointer("/context/session/pins") {
            None => Ok(Vec::new()),
            Some(Value::Array(pins)) => Ok(pins
                .iter()
                .filter(|pin| pin["id"] == DEC)
                .cloned()
                .collect()),
            Some(_) => Err("committed context.session.pins is not an array".into()),
        }
    }

    fn case(&self, sub: Sub) -> Result<(), String> {
        let repo = self.repository(sub)?;
        let before = (
            self.git(&repo, &["rev-parse", "HEAD"])?,
            self.git(&repo, &["status", "--porcelain"])?,
        );
        if !self
            .git(&repo, &["status", "--porcelain", "--", ".mdkg/config.json"])?
            .is_empty()
        {
            return Err("the probe config had uncommitted changes before context pin".into());
        }
        if !self.decision_pins(&repo, &before.0)?.is_empty() {
            return Err("the probe decision was already pinned before context pin".into());
        }
        let pin = [
            "context",
            "pin",
            DEC,
            "--by",
            "orchestrator",
            "--permanent",
            "--as",
            "orchestrator",
            "--json",
        ];
        let (code, out) = self.mdkg(&repo, sub, false, &pin)?;
        let after = (
            self.git(&repo, &["rev-parse", "HEAD"])?,
            self.git(&repo, &["status", "--porcelain"])?,
        );
        if sub == Sub::DevNull {
            if code == 0 {
                return Err("the pin was accepted with no identity in reach".into());
            }
            if diagnostic(&out) != "graph.identity_unset" {
                return Err(format!(
                    "refused with {:?}, not graph.identity_unset",
                    diagnostic(&out)
                ));
            }
            if after != before {
                return Err("a refused pin moved HEAD or wrote to the working tree".into());
            }
            return Ok(());
        }
        if code != 0 {
            return Err(format!(
                "the pin was refused (exit {code}): {}",
                diagnostic(&out)
            ));
        }
        if after.0 == before.0 {
            return Err("the pin committed nothing".into());
        }
        let pins = self.decision_pins(&repo, &after.0)?;
        if !matches!(pins.as_slice(), [pin] if pin["permanent"] == true && pin.get("until").is_none())
        {
            return Err("the pin's commit did not persist the decision as a permanent pin".into());
        }
        let who = self.git(
            &repo,
            &["log", "-1", "--format=%an <%ae>|%cn <%ce>", "HEAD"],
        )?;
        let me = format!("{NAME} <{EMAIL}>");
        if who != format!("{me}|{me}") {
            return Err(format!(
                "the pin's commit is by {who:?}, not the configured {me:?}"
            ));
        }
        Ok(())
    }
}

/// The first diagnostic's code in an mdkg JSON envelope, or `""`.
fn diagnostic(out: &Value) -> &str {
    out.pointer("/diagnostics/0/code")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn run(
    command: &mut Command,
    what: &str,
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    let out = run_bounded(command, None, 1 << 20, timeout).map_err(|e| format!("{what}: {e}"))?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}
