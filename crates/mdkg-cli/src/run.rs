//! Agent execution and `mdkg install`: the CLI over the `mdkg-run` crate,
//! whose watch preparation ([`mdkg_run::watch`]) and install
//! ([`mdkg_run::install::command`]) hold the logic. Here are clap's
//! argument types, the printers, and the CLI's own calls, which the launcher
//! takes as its [`Host`]. `install` runs through the registry's dispatcher
//! (`install.run`). The launcher reaches mail through this same binary's
//! JSON contract, as any other harness would, and leases through the
//! kernel's operations.

use std::path::{Path, PathBuf};

use clap::ValueEnum;
use mdkg_api::GraphError;
use mdkg_run::Outcome;
use mdkg_run::host::Host;
use mdkg_run::install::command::InstallRequest;
use mdkg_run::turn::TurnReport;
use mdkg_session::RunError;
use mdkg_session::{Harness, Role};

use crate::dispatch::Global;
use crate::output;

/// Clap's local wrapper over the registry identity (no independent value set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessArg(pub Harness);

macro_rules! cli_harnesses {
    ($(($variant:ident, $id:literal, $adapter:ident)),* $(,)?) => {
        #[allow(non_upper_case_globals)]
        impl HarnessArg {
            $(pub const $variant: Self = Self(Harness::$variant);)*
            const ALL: &'static [Self] = &[$(Self::$variant),*];
        }
    };
}
mdkg_session::harness_registry!(cli_harnesses);

impl ValueEnum for HarnessArg {
    fn value_variants<'a>() -> &'a [Self] {
        Self::ALL
    }
    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.as_str()))
    }
}

/// Clap's wrapper over the harnesses an agent definition may name (`agents
/// add` and `edit`): the registry's, then the hosted ones its host launches
/// (mdkg_session::AgentHarness; no value set of its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentHarnessArg(pub mdkg_session::AgentHarness);

impl ValueEnum for AgentHarnessArg {
    fn value_variants<'a>() -> &'a [Self] {
        static ALL: std::sync::LazyLock<Vec<AgentHarnessArg>> = std::sync::LazyLock::new(|| {
            mdkg_session::AgentHarness::all()
                .map(AgentHarnessArg)
                .collect()
        });
        &ALL
    }
    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.as_str()))
    }
}

/// Clap's local wrapper over the kernel's setups (no value set of its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupArg(pub mdkg_api::setup::Setup);

impl ValueEnum for SetupArg {
    fn value_variants<'a>() -> &'a [Self] {
        const ALL: [SetupArg; 3] = [
            SetupArg(mdkg_api::setup::Setup::ALL[0]),
            SetupArg(mdkg_api::setup::Setup::ALL[1]),
            SetupArg(mdkg_api::setup::Setup::ALL[2]),
        ];
        &ALL
    }
    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.name()).help(self.0.help()))
    }
}

/// `--role`'s values: the session roles' names, parsed to the role.
pub(crate) fn role_parser() -> impl clap::builder::TypedValueParser<Value = Role> {
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(Role::ALL.map(Role::as_str))
        .try_map(|name| Role::parse(&name).ok_or("not a role"))
}

pub(crate) fn graph_error(e: RunError) -> GraphError {
    e.into_graph_error()
}

/// The CLI's calls, as the launcher's watch and install take them: its
/// repository and lease inputs and caller, and the coordination calls it
/// owns.
pub(crate) const HOST: Host = Host {
    open: |root| crate::coord::Repo::open(root).map(|repo| repo.inner),
    actor: |repo, flag| repo.actor(flag.or_else(|| crate::caller().actor.clone())),
    ttl_ms: crate::coord::ttl_ms,
    now_ms: crate::coord::now_ms,
    notice: output::notice,
    lease_inputs: crate::coord::lease_inputs,
    library: crate::dispatch::library,
    bind: crate::coord::graph_git::bind,
    bind_read_only: |checkout| crate::coord::graph_git::bind_read_only(checkout, false),
    caller_env: crate::config_cmd::caller_env,
    receipts: mdkg_run::mail::ReceiptCallbacks {
        review_import: crate::msg::attest_review_import,
        baseline: crate::msg::receipt_baseline,
        activity: crate::msg::receipt_activity,
        deliver: crate::msg::deliver_receipt,
        fault: crate::msg::deliver_fault,
        clear: crate::msg::clear_faults,
        clears: crate::msg::fault_clears,
        sent: crate::msg::sent_to,
    },
};

/// A NO_REPLY turn's outcome: the agent answered NO_REPLY and the
/// launcher sent no final reply (e2e B17). It claims no more: the agent may
/// have mailed a reply itself (`msg send`, `channel_post`), a receipt may
/// still go to `reports_to`, and mail in a role lost during the turn stays
/// unacked.
fn no_reply(shown: usize) -> String {
    format!(
        "answered {} to {shown} message(s); the launcher sent no final reply",
        mdkg_session::digest::NO_REPLY
    )
}

pub(crate) fn print_turn(r: &TurnReport) {
    if let Some(receipt) = &r.receipt {
        if let Some(error) = &receipt.error {
            eprintln!("warning: {}", mdkg_session::digest::terminal_safe(error));
        }
        if let Some(path) = &receipt.path {
            println!(
                "turn receipt: {}",
                output::shown(&path.display().to_string())
            );
        }
    }
    for d in &r.dropped_allow {
        eprintln!(
            "warning: allow rule {} isn't passed to the agent: {}",
            output::shown(&d.rule),
            mdkg_session::digest::terminal_safe(&d.fix)
        );
    }
    // Everything here can carry text from mail or an agent (a reply that
    // echoes a body, a dry run's prompt): no escape sequence reaches the
    // operator's terminal.
    let safe = mdkg_session::digest::terminal_safe;
    let what = match r.outcome {
        Outcome::Idle => "idle: no unacked mail".to_string(),
        Outcome::Replied => format!(
            "replied {} to {} message(s)",
            r.reply_id.as_deref().unwrap_or("?"),
            r.shown.len()
        ),
        Outcome::NoReply => no_reply(r.shown.len()),
        Outcome::Ran => "ran; nothing to reply to".into(),
        Outcome::DryRun => "dry run".into(),
    };
    println!(
        "{}",
        safe(&format!(
            "{} ({:?}, {:?}): {what}",
            r.agent, r.harness, r.role
        ))
    );
    for receipt in &r.codex_hook_trust {
        let phase = if receipt.preview {
            "preview"
        } else {
            "spawn attempt"
        };
        println!(
            "Codex hook trust, {phase} {}: {}",
            receipt.attempt,
            safe(receipt.reason)
        );
    }
    if let Some(why) = &r.commit_refused {
        let code = r
            .commit_refused_code
            .as_deref()
            .unwrap_or("run.commit_refused");
        println!("nothing was committed ({}): {}", safe(code), safe(why));
    }
    if let Some(id) = &r.commit_note {
        println!("told the sender so in {}", safe(id));
    }
    if !r.launcher_notes.is_empty() {
        println!(
            "acked {} launcher note(s) unseen: {}",
            r.launcher_notes.len(),
            safe(&r.launcher_notes.join(", "))
        );
    }
    if !r.not_answered.is_empty() {
        println!(
            "acked {} message(s) no reply could reach as not answered: {}",
            r.not_answered.len(),
            safe(&r.not_answered.join(", "))
        );
    }
    if let Some(why) = &r.commit_note_failed {
        println!("couldn't tell the sender so: {}", safe(why));
    }
    if let Some(c) = &r.commit {
        println!("committed {}", safe(c));
    }
    if let Some(u) = &r.usage {
        let mut parts = Vec::new();
        if let Some(c) = u.cost_usd {
            parts.push(format!("${c:.4}"));
        }
        for (n, what) in [
            (u.input_tokens, "input"),
            (u.output_tokens, "output"),
            (u.cache_read_tokens, "cache-read"),
            (u.total_tokens, "total"),
        ] {
            if let Some(n) = n {
                parts.push(format!("{n} {what} tokens"));
            }
        }
        println!("usage: {}", parts.join(", "));
    }
    if let Some(reply) = &r.reply {
        println!("{}", safe(reply));
    }
    if let Some(cmd) = &r.command {
        println!(
            "command: {}",
            safe(&format!("{} {}", cmd.program.display(), cmd.args.join(" ")))
        );
    }
    if let Some(p) = &r.prompt {
        println!("prompt:\n{}", safe(p));
    }
}

/// `mdkg install`'s flags.
#[derive(Debug, clap::Args)]
pub struct InstallArgs {
    /// Show what would change and write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Put back everything install changed here, exactly as it was;
    /// refuses where a file was edited since.
    #[arg(long)]
    pub undo: bool,
    /// The mdkg binary the MCP configs run (default: this one, by its
    /// bare name when `PATH` finds this same file, else by its path as
    /// invoked).
    #[arg(long)]
    pub binary: Option<PathBuf>,
    /// Projections to add to the config's list, comma-separated:
    /// agents-md, mcp:claude, mcp:codex, mcp:opencode,
    /// skills:.agents/skills, skills:.claude/skills, hooks:claude,
    /// hooks:codex, hooks:opencode, hooks:git.
    #[arg(long, value_name = "LIST", conflicts_with = "undo")]
    pub enable: Option<String>,
    /// Projections to take off the list, comma-separated; mdkg's part
    /// of their files is removed, the rest kept.
    #[arg(long, value_name = "LIST", conflicts_with = "undo")]
    pub disable: Option<String>,
    /// Move this clone to the graph ref, or set its setup again:
    /// `personal` (the graph syncs with origin), `professional` (with
    /// --graph-remote, a private repository of your own, so the company
    /// remote is never touched) or `local` (no remote). Nothing is pushed
    /// until a person approves the remote.
    #[arg(long, value_enum, conflicts_with_all = ["undo", "checkout_mode"])]
    pub setup: Option<SetupArg>,
    /// The professional setup's graph remote: an existing remote that
    /// shares no URL with another.
    #[arg(long, value_name = "REMOTE", requires = "setup")]
    pub graph_remote: Option<String>,
    /// Allow publishing design to the code base for a professional or
    /// local setup (personal allows it already).
    #[arg(long, requires = "setup")]
    pub publish_design: bool,
    /// Create or refresh .worktrees/graph, a detached, read-only view of
    /// the graph ref.
    #[arg(long, conflicts_with_all = ["undo", "checkout_mode"])]
    pub view: bool,
    /// Install the hook projections the config lists (hooks:git,
    /// hooks:claude, hooks:codex, hooks:opencode). Hooks are opt-in:
    /// without this, install skips any not already installed in this
    /// checkout, and `--enable hooks:<name>` asks for that one. The shared
    /// hook files install writes are ignored: in .git/info/exclude for the
    /// professional setup, in .gitignore otherwise. Claude's per-user
    /// .claude/settings.local.json goes in .git/info/exclude when install
    /// creates it.
    #[arg(long, conflicts_with_all = ["undo", "checkout_mode"])]
    pub hooks: bool,
    /// Go back to checkout mode (0.7.0's layout) in this build: unsets
    /// mdkg.graph.ref and keeps the graph ref.
    #[arg(long, conflicts_with_all = ["undo", "enable", "disable"])]
    pub checkout_mode: bool,
    /// The actor the MCP servers it registers start as: install sets
    /// MDKG_ACTOR to it in each mcp:* entry's environment, keeping the
    /// entry's other variables. Everyone who starts a server from a
    /// committed config acts as this name.
    #[arg(long, value_name = "ACTOR", conflicts_with_all = ["undo", "checkout_mode"])]
    pub mcp_actor: Option<String>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

impl InstallArgs {
    /// The flags as install's request.
    pub(crate) fn request(&self) -> InstallRequest {
        InstallRequest {
            dry_run: self.dry_run,
            undo: self.undo,
            binary: self.binary.clone(),
            enable: self.enable.clone(),
            disable: self.disable.clone(),
            setup: self.setup.map(|s| s.0),
            graph_remote: self.graph_remote.clone(),
            publish_design: self.publish_design,
            view: self.view,
            hooks: self.hooks,
            checkout_mode: self.checkout_mode,
            mcp_actor: self.mcp_actor.clone(),
        }
    }

    /// Whether this install runs in ref mode or moves the clone to or
    /// from it ([`mdkg_run::install::command::installs_ref_mode`]).
    pub(crate) fn installs_ref_mode(&self, root: &Path) -> bool {
        mdkg_run::install::command::installs_ref_mode(root, &self.request())
    }
}

/// `install`, through the registry's dispatcher as `install.run`, with
/// this CLI's calls registered for it; the CLI prints its report.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    args: &InstallArgs,
    global: Global<'_>,
) -> u8 {
    mdkg_run::host::register(HOST);
    let json = global.json;
    let req = args.request();
    // Typed: a `--binary` that isn't UTF-8 has no JSON form, and install
    // refuses it in its own order, or ignores it.
    let dry_run = req.dry_run;
    let r = crate::dispatch::typed_call(op, req, global);
    // Paths and notes carry file names anyone may have chosen: no escape
    // sequence reaches the terminal (lease-guard, 2026-10-22).
    // Line breaks too: one could start a forged `note:` line (round 6).
    let safe = output::shown_path;
    output::emit(
        "install",
        json,
        r,
        |d: &mdkg_session::install::InstallReport| {
            // A dry run says what it would do, not what it did (e2e UX).
            for c in &d.changes {
                use mdkg_session::install::Action;
                let action = match (c.action, dry_run) {
                    (Action::Created, false) => "Created",
                    (Action::Updated, false) => "Updated",
                    (Action::Removed, false) => "Removed",
                    (Action::Created, true) => "Would create",
                    (Action::Updated, true) => "Would update",
                    (Action::Removed, true) => "Would remove",
                    (Action::Unchanged, _) => "Unchanged",
                };
                println!("{action} {}", safe(&c.path));
            }
            for n in &d.notes {
                println!("note: {}", safe(n));
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_format::Code;

    /// A run error's facts reach the diagnostic and its JSON as
    /// `facts.turns`, each a `harness_turns` item field for field; with
    /// none, the diagnostic has no `facts`.
    #[test]
    fn a_refusals_held_turns_reach_the_json_as_facts() {
        let mut e = RunError::failure("run.harness_orphaned", "an earlier turn may still run");
        e.facts = Some(Box::new(mdkg_format::Facts::default()));
        e.facts.as_mut().unwrap().turns.push(mdkg_format::TurnFact {
            turn_id: "turn-9".into(),
            state: "orphaned".into(),
            pid: Some(4242),
            group: Some(4242),
            deadline: None,
            code: Some("run.harness_orphaned".into()),
        });
        let d = graph_error(e).diagnostic;
        assert_eq!(d.code, Code::RunHarnessOrphaned);
        let out = serde_json::to_value(mdkg_api::envelope::DiagnosticOut::from(&*d)).unwrap();
        assert_eq!(
            out["facts"],
            serde_json::json!({"turns": [{
                "turn_id": "turn-9",
                "state": "orphaned",
                "pid": 4242,
                "group": 4242,
                "deadline": null,
                "code": "run.harness_orphaned",
            }]})
        );
        // The same item `agents status --json` lists in `harness_turns`.
        let status = mdkg_session::seam::classify::HarnessTurn {
            turn_id: "turn-9".into(),
            state: "orphaned".into(),
            pid: Some(4242),
            group: Some(4242),
            deadline: None,
            code: Some("run.harness_orphaned".into()),
        };
        assert_eq!(
            out["facts"]["turns"][0],
            serde_json::to_value(&status).unwrap()
        );
        let plain = graph_error(RunError::failure("run.harness_orphaned", "x")).diagnostic;
        let out = serde_json::to_value(mdkg_api::envelope::DiagnosticOut::from(&*plain)).unwrap();
        assert!(out.get("facts").is_none(), "{out}");
    }

    #[test]
    fn a_no_reply_turn_names_no_reply_id() {
        assert_eq!(
            no_reply(1),
            "answered NO_REPLY to 1 message(s); the launcher sent no final reply"
        );
    }
}
