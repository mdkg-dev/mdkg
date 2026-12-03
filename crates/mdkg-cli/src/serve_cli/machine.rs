//! `machine show`: this machine's harnesses, and whether each is signed
//! in, asked with each harness's own check, as `agents status` asks it. It
//! needs no graph, no agent and no store, and changes nothing.
//!
//! `machine join` (REACH1 R7): routes this checkout to its graph's store on
//! the machine that owns it, through the registry's `machine.join`
//! ([`mdkg_api::reach::join_op`]): the far side answers `status` for the
//! graph first, then `machine.id` and the graph's `reach` entry are written
//! to the machine-local config only. The other `machine` commands
//! (enrolment) aren't built yet.

use std::ffi::OsString;
use std::path::Path;

use clap::{Args, Subcommand};
use schemars::JsonSchema;
use serde::Serialize;

use crate::output;
use mdkg_run::harness::Adapted as _;

/// `machine`'s own words take no `--json`: each command does (`machine
/// show`, `machine join`), and an enrolment stub reads it among the words
/// it refuses.
#[derive(Debug, Args)]
pub struct MachineArgs {
    #[command(subcommand)]
    pub(super) action: Option<MachineAction>,
}

#[derive(Debug, Subcommand)]
pub(super) enum MachineAction {
    /// This machine's harnesses: whether each is installed, its version,
    /// whether it is signed in (true, false, or null when that can't be
    /// told), and the command that signs it in.
    ///
    /// Each harness is asked with its own check (`claude auth status`,
    /// `codex login status`); OpenCode keeps its own config, so it is null.
    /// No account, login method or key is shown, and no Keychain entry is
    /// read or listed.
    #[command(after_help = examples!("machine show", "machine show --json"))]
    Show {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Route this checkout to its graph's store on the machine that owns it:
    /// every command and MCP tool then runs there, over the transport, and
    /// this checkout's own store is never opened.
    ///
    /// Runs `status` over the transport, which the far side answers only for
    /// GRAPH_ID; then writes `machine.id` and `reach.<GRAPH_ID>` to the
    /// machine-local config (<git common dir>/mdkg/config.local.json) only.
    /// A failed check writes nothing.
    #[command(after_help = examples!(
        "machine join 01a14e1c-d1d0-7736-ad27-52784b651f79 --machine mac --host desktop --host-root /srv/repo/.worktrees/graph --transport ssh desktop /usr/local/bin/mdkg"
    ))]
    Join(JoinArgs),
    /// The enrolment commands, not built yet: they refuse.
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

#[derive(Debug, Args)]
pub(super) struct JoinArgs {
    /// The graph's id, as its `.mdkg/config.json` names it.
    #[arg(value_name = "GRAPH_ID")]
    graph_id: String,
    /// This machine's name (`machine.id`).
    #[arg(long, value_name = "ID")]
    machine: String,
    /// The machine that owns the graph's store.
    #[arg(long, value_name = "ID")]
    host: String,
    /// The graph's root on that machine: the far side's `--root`.
    #[arg(long = "host-root", value_name = "PATH")]
    host_root: String,
    /// Enrolled hub peer. Place before --transport.
    #[arg(long, value_name = "NAME")]
    peer: Option<String>,
    /// The program and arguments that reach that machine's mdkg (the far
    /// mdkg's absolute path last); `--root <PATH> serve --stdio` follows
    /// them. Everything after it is the transport.
    #[arg(
        long,
        value_name = "ARGV",
        num_args = 1..,
        allow_hyphen_values = true,
        required = true
    )]
    transport: Vec<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

impl MachineArgs {
    pub(super) fn name(&self) -> &'static str {
        match self.action {
            Some(MachineAction::Show { .. }) => "machine.show",
            Some(MachineAction::Join(_)) => "machine.join",
            _ => "machine",
        }
    }

    pub(super) fn json(&self) -> bool {
        match &self.action {
            Some(MachineAction::Show { json }) => *json,
            Some(MachineAction::Join(a)) => a.json || a.transport.iter().any(|t| t == "--json"),
            Some(MachineAction::Other(rest)) => rest.iter().any(|a| a == "--json"),
            None => false,
        }
    }

    /// Runs it, when it's built (`machine show`, `machine join`); `None`
    /// for the rest, which refuse.
    pub(super) fn run(&self, root: Option<&Path>, actor: Option<String>) -> Option<u8> {
        match &self.action {
            Some(MachineAction::Show { .. }) => Some(show(root, self.json())),
            Some(MachineAction::Join(a)) => Some(join(root, actor, a, self.json())),
            _ => None,
        }
    }
}

/// This machine as `machine show` reports it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MachineShowData {
    /// This build of mdkg, as `version` reports it.
    pub build: mdkg_session::builds::Build,
    /// One entry per harness this build supports, in its registry order.
    pub harnesses: Vec<HarnessData>,
}

/// One harness on this machine.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HarnessData {
    /// The harness: `claude`, `codex` or `opencode`.
    pub harness: String,
    /// Whether `<program> --version` ran and succeeded.
    pub installed: bool,
    /// The first line its `--version` printed; null when not installed.
    pub version: Option<String>,
    /// The program mdkg runs for it, unless `program_override` names the
    /// variable that sets another.
    pub program: String,
    /// The variable that names another program for this harness, when it
    /// is set. Its value is never shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program_override: Option<String>,
    /// Whether the harness is signed in, by its own check: true or false,
    /// or null when that can't be told (not installed, a check that didn't
    /// finish or gave an answer it doesn't know, or a harness that keeps
    /// its own config, as OpenCode does). Never which account or method.
    pub logged_in: Option<bool>,
    /// The command that signs it in.
    pub login_command: String,
    /// When it was checked (RFC 3339, UTC).
    pub checked_at: String,
    /// What its adapter supports (`resume`, `hooks.turn_stop`, ...).
    pub capabilities: Vec<String>,
}

/// Each harness, asked in the environment its turns start with (keys
/// withheld, as the login check in `agents status` runs), from `cwd`.
fn harnesses(cwd: &Path) -> Vec<HarnessData> {
    mdkg_session::Harness::ALL
        .into_iter()
        .map(|h| {
            let adapter = h.adapter();
            let env = mdkg_run::env::Environment::new(h, &mdkg_run::policy::Env::default());
            let program = h.program();
            let version = mdkg_run::auth::version(h, &program, cwd, &env);
            let logged_in = match version {
                None => None,
                // A check that can't tell (it didn't finish, or answered
                // in a way the adapter doesn't know) is null, not false.
                Some(_) => match mdkg_run::auth::login_known(h, &program, cwd, &env) {
                    Some(mdkg_run::auth::Login::In { .. }) => Some(true),
                    Some(mdkg_run::auth::Login::Out) => Some(false),
                    Some(mdkg_run::auth::Login::Own) | None => None,
                },
            };
            let override_var = adapter.program_override();
            HarnessData {
                harness: h.as_str().to_owned(),
                installed: version.is_some(),
                version,
                program: h.as_str().to_owned(),
                program_override: std::env::var_os(override_var)
                    .filter(|v| !v.is_empty())
                    .map(|_| override_var.to_owned()),
                logged_in,
                login_command: adapter.login_command().to_owned(),
                checked_at: mdkg_format::time::rfc3339(mdkg_format::time::now_ms()),
                capabilities: adapter
                    .capabilities()
                    .iter()
                    .map(|c| (*c).to_owned())
                    .collect(),
            }
        })
        .collect()
}

pub(super) fn show(root: Option<&Path>, json: bool) -> u8 {
    let cwd = root
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(std::env::temp_dir);
    let data = MachineShowData {
        build: crate::version::build(),
        harnesses: harnesses(&cwd),
    };
    output::emit("machine.show", json, output::Report::ok(data), |data| {
        for h in &data.harnesses {
            let signed_in = match h.logged_in {
                Some(true) => "signed in",
                Some(false) => "signed out",
                None => "sign-in unknown",
            };
            let installed = h
                .version
                .as_deref()
                .map_or_else(|| "not installed".to_owned(), output::shown);
            println!(
                "{}: {signed_in} ({installed}); sign in with `{}`",
                h.harness, h.login_command
            );
        }
    })
}

/// `machine join`: its request bound from the command line, then the
/// registry's `machine.join` ([`mdkg_api::reach::join_op`]) in the
/// checkout's folder, acting as `actor` (`--as`, `$MDKG_ACTOR`, or the
/// worktree's folder name) for the far side's `status`. A `--json` after
/// `--transport` is this command's flag, not the transport's.
fn join(root: Option<&Path>, actor: Option<String>, a: &JoinArgs, json: bool) -> u8 {
    let root = root
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let req = mdkg_api::reach::JoinRequest {
        graph_id: a.graph_id.clone(),
        machine: a.machine.clone(),
        host: a.host.clone(),
        host_root: a.host_root.clone(),
        peer: a.peer.clone(),
        transport: a
            .transport
            .iter()
            .filter(|t| *t != "--json")
            .cloned()
            .collect(),
    };
    let named = actor.filter(|a| !a.trim().is_empty());
    let (resolved, _) = crate::dispatch::actor(&named, false, &root, named.clone());
    let op = crate::registry::ops()
        .iter()
        .find(|op| op.name == "machine.join")
        .expect("machine join is an operation");
    let global = crate::dispatch::Global {
        root: &root,
        actor: resolved,
        actor_named: named.is_some(),
        actor_override: named.is_some(),
        caller: crate::caller().clone(),
        json,
        options: crate::dispatch::options(mdkg_api::Upgrade::for_this_process(), false),
    };
    crate::dispatch::run_body(
        op,
        crate::dispatch::body_of(&req),
        global,
        |d: &mdkg_api::reach::JoinData| {
            println!(
                "this checkout now reaches graph {} on {} (checked with `status`); {} names it",
                d.graph_id,
                d.host,
                output::shown(&d.config)
            );
        },
    )
}
