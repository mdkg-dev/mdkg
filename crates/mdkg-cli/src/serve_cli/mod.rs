//! serve's commands: `serve`, `machine`, `person`, `remote`, `git-serve`
//! and `git-hook` (the serve edd). main.rs flattens [`ServeCommand`] into its
//! command list and hands every one to [`early`], before any graph is
//! found, then to [`run`] if `early` passes. So each command is added here
//! and in its own module, and main.rs never changes for one.
//!
//! A command not built yet refuses with `api.unsupported`, naming the
//! command and nothing that was typed. It's hidden from `--help`, and so
//! from docs/commands.md, until built: the lane that builds one drops its
//! `hide` and regenerates the doc. `git-serve` and `git-hook` are built
//! (lane L4); `git-hook` stays hidden, since only its generated hooks run it.
//! `serve` is built (lane serve-run).

mod git_hook;
mod git_serve;
mod machine;
mod serve;
/// Startup errors on stdio use the same typed response as request refusals.
pub(crate) fn startup_failure(
    command: &crate::Command,
    error: mdkg_api::GraphError,
) -> std::process::ExitCode {
    if matches!(command, crate::Command::Serve(ServeCommand::Serve(args)) if args.stdio) {
        return serve::refuse_startup(error).into();
    }
    let exit = error.exit_code();
    crate::early_failure(command.name(), command.json(), *error.diagnostic, exit)
}

pub(crate) use machine::MachineShowData;

pub(crate) use serve::{ServeData, ServeStatusData};

use std::ffi::OsString;
use std::path::Path;

use clap::{Args, Subcommand};
use mdkg_api::ErrorKind;
use mdkg_api::graph_ref::Authority;
use mdkg_format::{Code, Diagnostic};

use crate::output;

#[derive(Debug, Subcommand)]
pub enum ServeCommand {
    /// Serve this graph over a Unix socket and optional loopback TCP.
    ///
    /// The network API is still a draft. Use `serve status` to check whether
    /// the local API is running.
    Serve(serve::ServeArgs),
    /// This machine: its harnesses and whether each is signed in
    /// (`machine show`). Enrolment commands aren't built yet.
    Machine(machine::MachineArgs),
    /// People's keys for acting over the network: enroll, approve, list,
    /// revoke (not built yet).
    #[command(hide = true)]
    Person(Stub),
    /// Bind this clone to a coordinator on another machine (not built
    /// yet).
    #[command(hide = true)]
    Remote(Stub),
    /// The receiving side of git between machines: the ssh forced command
    /// `authorized_keys` names for a machine's key, run by sshd as the
    /// repository owner.
    #[command(name = "git-serve")]
    GitServe(GitServeArgs),
    /// The receiving hooks `git-serve` installs for its pushes; git runs
    /// them, never a person, so it stays out of --help and the command
    /// docs (orchestrator, #11064).
    #[command(name = "git-hook", hide = true)]
    GitHook(GitHookArgs),
}

#[derive(Debug, Args)]
pub struct GitServeArgs {
    /// The machine whose key this is, as approved for the graph.
    #[arg(value_name = "MACHINE_ID")]
    machine: String,
}

#[derive(Debug, Args)]
pub struct GitHookArgs {
    #[command(subcommand)]
    hook: HookCommand,
}

#[derive(Debug, Subcommand)]
enum HookCommand {
    /// git's pre-receive hook: every ref of the push, on stdin.
    PreReceive,
    /// git's update hook: one ref.
    Update {
        #[arg(value_name = "REF")]
        refname: String,
        old: String,
        new: String,
    },
}

/// A command not built yet: it takes any arguments, so it refuses the
/// same way however it's called.
#[derive(Debug, Args)]
pub struct Stub {
    /// Print JSON.
    #[arg(long)]
    json: bool,
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        hide = true,
        value_name = "ARGS"
    )]
    rest: Vec<OsString>,
}

impl Stub {
    fn json(&self) -> bool {
        self.json || self.rest.iter().any(|a| a == "--json")
    }
}

impl ServeCommand {
    fn stub(&self) -> Option<&Stub> {
        match self {
            ServeCommand::Person(s) | ServeCommand::Remote(s) => Some(s),
            ServeCommand::Serve(_)
            | ServeCommand::Machine(_)
            | ServeCommand::GitServe(_)
            | ServeCommand::GitHook(_) => None,
        }
    }

    /// The command's name: its envelope's schema once it's built.
    pub fn name(&self) -> &'static str {
        match self {
            // `serve status` answers as `mdkg.serve.status.v1`, early
            // failures included (#11581 item 1).
            ServeCommand::Serve(serve::ServeArgs {
                action: Some(serve::ServeAction::Status { .. }),
                ..
            }) => "serve.status",
            ServeCommand::Serve(_) => "serve",
            ServeCommand::Machine(a) => a.name(),
            ServeCommand::Person(_) => "person",
            ServeCommand::Remote(_) => "remote",
            ServeCommand::GitServe(_) => "git-serve",
            ServeCommand::GitHook(_) => "git-hook",
        }
    }

    /// `git-serve` and `git-hook` write git's protocol and stderr only.
    pub fn json(&self) -> bool {
        match self {
            ServeCommand::Serve(a) => a.json(),
            ServeCommand::Machine(a) => a.json(),
            _ => self.stub().is_some_and(Stub::json),
        }
    }
}

/// Runs a command that needs no graph, before main.rs looks for one:
/// `Some(exit)` when it ran, `None` to go on to [`run`] with the graph.
pub fn early(root: Option<&Path>, actor: Option<String>, c: &ServeCommand) -> Option<u8> {
    match c {
        ServeCommand::GitServe(a) => Some(match this_mdkg() {
            Ok(exe) => git_serve::serve(
                &a.machine,
                std::env::vars_os(),
                &exe,
                &git_serve::production(),
            ),
            Err(e) => {
                eprintln!("mdkg git-serve: can't find its own program: {e}");
                1
            }
        }),
        ServeCommand::GitHook(a) => {
            let (hook, args) = match &a.hook {
                HookCommand::PreReceive => (git_hook::Hook::PreReceive, vec![]),
                HookCommand::Update { refname, old, new } => (
                    git_hook::Hook::Update,
                    vec![refname.clone(), old.clone(), new.clone()],
                ),
            };
            let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
            // git runs hooks in the repository's git folder.
            let git_dir = std::env::current_dir().unwrap_or_default();
            Some(git_hook::run(
                hook,
                &args,
                std::io::stdin().lock(),
                &env,
                &git_dir,
                &git_serve::production(),
            ))
        }
        // serve needs the graph and its store.
        ServeCommand::Serve(_) => None,
        ServeCommand::Machine(a) => a.run(root, actor).or_else(|| Some(not_built(c))),
        _ => Some(not_built(c)),
    }
}

/// This program's absolute path, links resolved: the one the hooks name.
fn this_mdkg() -> std::io::Result<std::path::PathBuf> {
    std::fs::canonicalize(std::env::current_exe()?)
}

/// Runs a command with the graph at `root` and the checked actor. `gate` is
/// the committed authority main read in ref mode, where `root` is the
/// checkout and holds no graph config.
pub fn run(root: &Path, _actor: Option<String>, gate: Option<&Authority>, c: &ServeCommand) -> u8 {
    match c {
        ServeCommand::Serve(a) => {
            if let Some(gate) = gate
                && !a.stdio
                && a.action.is_none()
                && let Err(e) = mdkg_api::serve::ref_mode_root(root, &gate.graph_id)
            {
                return output::emit("serve", a.json(), output::Report::<()>::failed(e), |_| {});
            }
            serve::run(root, gate, a)
        }
        _ => not_built(c),
    }
}

fn not_built(c: &ServeCommand) -> u8 {
    let name = c.name();
    let d = Diagnostic::error(
        Code::ApiUnsupported,
        format!("`{name}` isn't built in this version of mdkg"),
    )
    .with_hint("serve and its commands arrive in a later release");
    let report: output::Report<()> = output::Report {
        data: None,
        diagnostics: vec![d],
        failure: Some(ErrorKind::Usage),
    };
    // `mdkg.cli.v1`, as for a parse failure: an unbuilt command has no
    // schema of its own yet, and `mdkg schema cli` has this one.
    output::emit("cli", c.json(), report, |_| {})
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::{Cli, Command};

    fn parse(args: &[&str]) -> super::ServeCommand {
        let cli = Cli::try_parse_from(std::iter::once("mdkg").chain(args.iter().copied()))
            .expect("parses");
        match cli.command {
            Command::Serve(c) => c,
            other => panic!("not a serve command: {other:?}"),
        }
    }

    #[test]
    fn every_stub_parses_with_any_arguments() {
        for (args, name, json) in [
            (&["serve"][..], "serve", false),
            (&["serve", "--json"], "serve", true),
            (&["serve", "status", "--json"], "serve.status", true),
            (
                &["serve", "--root", ".", "--listen", "127.0.0.1:7000"],
                "serve",
                false,
            ),
            (&["machine", "show", "--json"], "machine.show", true),
            (&["machine", "show"], "machine.show", false),
            (&["machine", "list", "--pending", "--json"], "machine", true),
            (
                &["machine", "approve", "m1", "--code", "12345678"],
                "machine",
                false,
            ),
            (
                &["remote", "attach", "https://h", "--fingerprint", "mdkg:x"],
                "remote",
                false,
            ),
            (
                &["person", "approve", "human:a", "--pending", "p1"],
                "person",
                false,
            ),
            (&["person", "list", "--json"], "person", true),
            (&["git-serve", "0190"], "git-serve", false),
            (&["git-hook", "pre-receive"], "git-hook", false),
            (
                &["git-hook", "update", "refs/heads/a", "0", "1"],
                "git-hook",
                false,
            ),
        ] {
            let c = parse(args);
            assert_eq!(c.name(), name, "{args:?}");
            assert_eq!(c.json(), json, "{args:?}");
        }
    }

    #[test]
    fn every_stub_refuses_before_the_graph() {
        // serve is built: it needs the graph and its store.
        assert_eq!(super::early(None, None, &parse(&["serve"])), None);
        assert_eq!(super::early(None, None, &parse(&["serve", "status"])), None);
        for args in [
            &["machine"][..],
            &["machine", "approve", "m1"],
            &["person"],
            &["remote"],
        ] {
            let c = parse(args);
            assert_eq!(super::early(None, None, &c), Some(1), "{args:?}");
        }
    }
}
