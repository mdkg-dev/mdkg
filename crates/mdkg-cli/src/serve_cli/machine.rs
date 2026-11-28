//! `machine show`: this machine's harnesses, and whether each is signed
//! in, asked with each harness's own check, as `agents status` asks it. It
//! needs no graph, no agent and no store, and changes nothing. The other
//! `machine` commands (enrolment) aren't built yet.

use std::ffi::OsString;
use std::path::Path;

use clap::{Args, Subcommand};
use schemars::JsonSchema;
use serde::Serialize;

use crate::output;
use mdkg_run::harness::Adapted as _;

#[derive(Debug, Args)]
pub struct MachineArgs {
    /// Print JSON.
    #[arg(long)]
    pub(super) json: bool,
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
    /// The enrolment commands, not built yet: they refuse.
    #[command(external_subcommand)]
    Other(Vec<OsString>),
}

impl MachineArgs {
    pub(super) fn name(&self) -> &'static str {
        match self.action {
            Some(MachineAction::Show { .. }) => "machine.show",
            _ => "machine",
        }
    }

    pub(super) fn json(&self) -> bool {
        match &self.action {
            Some(MachineAction::Show { json }) => *json || self.json,
            Some(MachineAction::Other(rest)) => self.json || rest.iter().any(|a| a == "--json"),
            None => self.json,
        }
    }

    /// Whether it is built: `machine show` is; the rest refuse.
    pub(super) fn built(&self) -> bool {
        matches!(self.action, Some(MachineAction::Show { .. }))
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
