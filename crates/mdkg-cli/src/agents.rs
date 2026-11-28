//! Manage committed agent definitions and supervise their turns.
//!
//! `agents add`, `edit` and `rm` manage `.mdkg/agents/<name>.json`.
//! `agents up` watches for mail; explicit names with `--once` run a manual
//! pass. Runtime state and interactive session registrations stay local.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use mdkg_api::GraphError;
use mdkg_format::{Code, Diagnostic, Severity, program::BIN};
use mdkg_run::agents::up::{GraphSync, Interface, Show, TermBell, UpRequest};
use mdkg_run::supervise::{self, Event};
use mdkg_run::{TurnReport, receiver};
use mdkg_session::Role;
use serde::Serialize;

use crate::output::{self, Report};
use crate::run::{self, HarnessArg, graph_error};

mod events;
mod logs;
mod stop;
mod turns;

use mdkg_api::agents::definition::DefinitionData;
use mdkg_api::agents::{display_error, redact_diagnostic};
use mdkg_run::agents::prepare::PrepareData;
use mdkg_run::agents::receipt_warning;
use mdkg_run::agents::resume::{RECOVERY_METADATA, ResumeData};
use mdkg_run::agents::status::{EnvMode, StatusData};
use mdkg_run::agents::use_key::UseKeyData;

pub use events::{EventsArgs, EventsData};
pub use logs::{LogsArgs, LogsData};
pub use stop::{StopArgs, StopData};
pub use turns::{TurnsArgs, TurnsData};

#[derive(Debug, Subcommand)]
pub enum AgentsCommand {
    /// Create a committed agent definition in .mdkg/agents/.
    Add(Box<DefinitionArgs>),
    /// Update an agent definition; fields not given stay as they are.
    Edit(Box<DefinitionArgs>),
    /// Remove a committed definition, keeping local sessions and history.
    Rm {
        agent: String,
        #[arg(long)]
        json: bool,
    },
    /// Wake agents on their mail and run their turns under their policies,
    /// until stopped.
    #[command(after_help = examples!("agents up", "agents up --once", "agents up worker-1 --max-turns 3"))]
    Up(UpArgs),
    /// Create or verify a worker's worktree without running a turn.
    /// Only outside an agent turn; prints the canonical working directory.
    #[command(after_help = examples!("agents prepare worker-1", "agents prepare worker-1 --json"))]
    Prepare {
        agent: String,
        #[arg(long)]
        json: bool,
    },
    /// Stop agents: with --drain a turn in flight finishes, then each
    /// agent's supervisor admits no more of its turns, and nothing is
    /// killed; with --now the supervisor interrupts the turn in flight
    /// first. Inside an agent's turn it may drain only that agent.
    #[command(after_help = examples!("agents stop worker-1 --drain", "agents stop --all --drain --wait 600", "agents stop worker-1 --now --wait 120"))]
    Stop(StopArgs),
    /// Show a turn's output, normalized across harnesses, or follow an
    /// agent's turns as they run.
    #[command(after_help = examples!("agents logs worker-1", "agents logs worker-1 --follow --json", "agents logs worker-1 --follow --after turn:1 --json"))]
    Logs(LogsArgs),
    /// List an agent's turns, newest first: each one's id, number, times,
    /// outcome and receipt, a page at a time.
    #[command(after_help = examples!("agents turns worker-1 --json", "agents turns worker-1 --limit 20 --before 41 --json", "agents turns worker-1 --turn 7 --json"))]
    Turns(TurnsArgs),
    /// Replay the supervisors' lifecycle events from a cursor: started,
    /// idle, turn started and ended, refused, faulted, draining, exited,
    /// stopped, and vanished (killed or crashed). Reads only. `--wait`
    /// long-polls for the next events, and `--follow` prints them as they
    /// land; both wake when an event is appended, without polling.
    #[command(after_help = examples!("agents events --json", "agents events --after <cursor> --json", "agents events --after <cursor> --wait 60 --json", "agents events --follow --json"))]
    Events(EventsArgs),
    /// Show the agents, their policies, and the threads the loop guard
    /// paused.
    #[command(after_help = examples!("agents status", "agents status --json", "agents status --no-probe --json"))]
    Status {
        /// Run no probe: no harness login check, Keychain listing or
        /// billing read, so it's cheap to poll. `auth` and `billing` are
        /// left out.
        #[arg(long)]
        no_probe: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the agents the settings define, each with the layer that
    /// defines it and every layer with an entry for it. Reads settings only:
    /// nothing is probed and no saved state is read.
    #[command(after_help = examples!("agents list", "agents list --json"))]
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Bill an agent's next turn, one, on your API key, after its
    /// subscription hit its usage limit. Nothing charges the key on its own;
    /// the agent's policy must allow this (`auth.api_key_fallback`). Refused
    /// inside an agent's turn, and for an agent's own actor: a person runs
    /// it from their own terminal.
    #[command(name = "use-key", after_help = examples!("agents use-key worker-1"))]
    UseKey {
        /// The agent's name (its actor id).
        agent: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Let a thread the loop guard paused run again, or all of an agent's.
    #[command(after_help = examples!("agents resume worker-1", "agents resume worker-1 --thread <thread>"))]
    Resume {
        /// The agent's name (its actor id).
        agent: String,
        /// Clear only this loop-guard thread. Without it, an interactive
        /// receiver also waits for a new primary prompt to select its route.
        #[arg(long)]
        thread: Option<String>,
        /// Confirm the current physical store when retaining a foreign record.
        #[arg(long, conflicts_with = "thread")]
        store: Option<String>,
        /// Preserve full recovery context in an immutable archive.
        #[arg(long, conflicts_with = "thread")]
        archive_context: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl AgentsCommand {
    pub fn name(&self) -> &'static str {
        match self {
            AgentsCommand::Add(_) => "agents.add",
            AgentsCommand::Edit(_) => "agents.edit",
            AgentsCommand::Rm { .. } => "agents.rm",
            AgentsCommand::Up(_) => "agents.up",
            AgentsCommand::Prepare { .. } => "agents.prepare",
            AgentsCommand::Stop(_) => "agents.stop",
            AgentsCommand::Logs(_) => "agents.logs",
            AgentsCommand::Turns(_) => "agents.turns",
            AgentsCommand::Events(_) => "agents.events",
            AgentsCommand::Status { .. } => "agents.status",
            AgentsCommand::List { .. } => "agents.list",
            AgentsCommand::Resume { .. } => "agents.resume",
            AgentsCommand::UseKey { .. } => "agents.use-key",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            AgentsCommand::Add(a) | AgentsCommand::Edit(a) => a.json,
            AgentsCommand::Rm { json, .. } => *json,
            AgentsCommand::Up(a) => a.json,
            AgentsCommand::Prepare { json, .. } => *json,
            AgentsCommand::Stop(a) => a.json,
            AgentsCommand::Logs(a) => a.json,
            AgentsCommand::Turns(a) => a.json,
            AgentsCommand::Events(a) => a.json,
            AgentsCommand::Status { json, .. }
            | AgentsCommand::List { json }
            | AgentsCommand::Resume { json, .. }
            | AgentsCommand::UseKey { json, .. } => *json,
        }
    }
}

#[derive(Debug, Args)]
pub struct DefinitionArgs {
    /// The actor name and definition filename, without .json.
    pub agent: String,
    /// Read a complete definition from this JSON file before applying flags.
    #[arg(long)]
    pub file: Option<PathBuf>,
    #[arg(long, value_enum)]
    pub harness: Option<HarnessArg>,
    #[arg(long, value_parser = run::role_parser())]
    pub role: Option<Role>,
    #[arg(long, conflicts_with = "worktree")]
    pub cwd: Option<PathBuf>,
    /// Give a worker its own worktree (the default without --cwd).
    #[arg(long, conflicts_with = "cwd")]
    pub worktree: bool,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long)]
    pub effort: Option<String>,
    #[arg(long)]
    pub base: Option<String>,
    #[arg(long)]
    pub instructions: Option<String>,
    /// Per-agent turn policy, as a JSON object.
    #[arg(long)]
    pub policy: Option<String>,
    /// Mail delivery shape (batch by default).
    #[arg(long, value_parser = ["batch", "digest"])]
    pub delivery: Option<String>,
    /// The actor receiving turn receipts and faults: turn errors and refused
    /// replies (default: orchestrator).
    #[arg(long)]
    pub reports_to: Option<String>,
    /// The goal node this agent pursues: its `goal next` without an id
    /// takes this goal.
    #[arg(long)]
    pub goal: Option<String>,
    /// Mail kinds that start a turn (comma-separated or repeated). With no
    /// values, disable mail-triggered wakes; --unset wake_kinds restores defaults.
    #[arg(long, value_delimiter = ',', num_args = 0..=1)]
    pub wake_kinds: Option<Vec<String>>,
    /// Reserved remote definition reference; this release does not run it.
    #[arg(long)]
    pub extends: Option<String>,
    /// Cross-harness preset (auto; other values are reserved).
    #[arg(long)]
    pub mode: Option<String>,
    /// Harness-native sandbox override.
    #[arg(long)]
    pub sandbox: Option<String>,
    /// Harness-native approvals override.
    #[arg(long)]
    pub approvals: Option<String>,
    /// Remove an optional field; repeat for several fields.
    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(mdkg_api::agents::definition::UNSETTABLE))]
    pub unset: Vec<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct UpArgs {
    /// The agents to run (default: configured agents, else saved agents,
    /// plus interactive registrations without a headless spec).
    pub agents: Vec<String>,
    /// Run what's waiting now, then stop.
    #[arg(long)]
    pub once: bool,
    /// Stop each agent after this many turns.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub max_turns: Option<u64>,
    /// End each idle wait after this many seconds and wait again (at least
    /// 30 under a supervisor). Without it an idle wait has no deadline: it
    /// ends for mail, a stop, or a retry or cooldown that comes due.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub wait: Option<u64>,
    /// Each agent's first turn starts a new session.
    #[arg(long)]
    pub fresh: bool,
    /// Instructions for a manual pass. Requires names and --once.
    #[arg(long)]
    pub prompt: Option<String>,
    /// The reply kind for a manual pass.
    #[arg(long)]
    pub reply_kind: Option<String>,
    /// Override the most messages shown in each turn.
    #[arg(long, allow_negative_numbers = true)]
    pub limit: Option<i64>,
    /// Override the turn timeout in seconds.
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Keep each turn's logs after importing its reply.
    #[arg(long)]
    pub keep_logs: bool,
    /// Print the planned command and prompt. Requires names and --once.
    #[arg(long)]
    pub dry_run: bool,
    /// The mdkg binary the agents' MCP servers run (default: this one, by
    /// its bare name when `PATH` finds this same file, else by its path as
    /// invoked).
    #[arg(long)]
    pub binary: Option<PathBuf>,
    /// OpenCode only: allow its Zen models (throwaway smoke turns).
    #[arg(long)]
    pub allow_zen: bool,
    /// Print one JSON envelope per event, a line each.
    #[arg(long)]
    pub json: bool,
}

impl UpArgs {
    /// What `agents up` runs ([`mdkg_run::agents::up::up`]).
    fn request(&self) -> UpRequest {
        UpRequest {
            agents: self.agents.clone(),
            once: self.once,
            max_turns: self.max_turns,
            wait: self.wait,
            fresh: self.fresh,
            prompt: self.prompt.clone(),
            reply_kind: self.reply_kind.clone(),
            limit: self.limit,
            timeout: self.timeout,
            keep_logs: self.keep_logs,
            dry_run: self.dry_run,
            binary: self.binary.clone(),
            allow_zen: self.allow_zen,
            json: self.json,
        }
    }
}

/// One event of `agents up`, as its JSON lines carry it.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct UpEvent {
    pub agent: String,
    /// `turn`, `wake`, `paused`, `manual`, `trouble` or `stopped` (drained
    /// by `agents stop`).
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake: Option<receiver::Report>,
    /// Threads the loop guard paused, with mail waiting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused: Vec<String>,
    /// Seconds until the soonest paused thread runs again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_secs: Option<u64>,
}

pub use mdkg_api::agents::list::ListData;

/// `agents status`'s line for a supervisor start that met a graph writer
/// mid-commit.
fn sync_wait_line(w: &supervise::registry::SyncWait) -> String {
    match w.outcome {
        supervise::registry::SyncOutcome::Waited => format!(
            "graph sync: its supervisor waited {} s for a graph writer mid-commit as it started",
            w.waited_s
        ),
        supervise::registry::SyncOutcome::Failed => format!(
            "graph sync: its supervisor ended after waiting {} s for a graph writer mid-commit ({}); start it again once the graph checkout is clean",
            w.waited_s,
            w.code.as_deref().unwrap_or("unknown")
        ),
    }
}

/// `agents status`'s line for a running supervisor's build: the one it
/// recorded at start, since when, and `stale build` with the build reading
/// the status when the two differ. None for a gone supervisor or an older
/// build's record without a build.
fn supervisor_build_line(s: &mdkg_run::turn::observe::SupervisorView) -> Option<String> {
    let build = s.build.as_ref().filter(|_| s.state == "running")?;
    Some(format!(
        "supervisor pid {}: mdkg {} at {}{}{}",
        s.pid,
        build.version,
        build.commit,
        s.build_since
            .as_deref()
            .map(|at| format!(" since {at}"))
            .unwrap_or_default(),
        s.stale_build
            .as_ref()
            .map(|d| format!(
                ", stale build (this status runs {} at {})",
                d.current.version, d.current.commit
            ))
            .unwrap_or_default()
    ))
}

/// `up` refused: with `--json`, one envelope on one line, as its events.
fn failed(mut e: GraphError, json: bool) -> u8 {
    if json {
        print_line_failure(*e.diagnostic);
    } else {
        redact_diagnostic(&mut e.diagnostic);
        output::eprint_diagnostic(&e.diagnostic);
    }
    e.kind.exit_code()
}

/// A failed `agents up` envelope on one line, as its events are.
pub fn print_line_failure(mut d: mdkg_format::Diagnostic) {
    redact_diagnostic(&mut d);
    let failed = mdkg_api::Report::<UpEvent>::refused(mdkg_api::ErrorKind::Failure, d);
    let envelope = mdkg_api::envelope::envelope("agents.up", failed);
    println!("{}", serde_json::to_string(&envelope).unwrap_or_default());
}

fn emit_event(agent: &str, ev: &Event<'_>, json: bool) {
    let safe = mdkg_session::digest::terminal_safe;
    let (data, diag): (UpEvent, Option<GraphError>) = match ev {
        Event::Turn(Ok(r)) => {
            let mut report = r.clone();
            for dropped in &mut report.dropped_allow {
                dropped.rule = crate::config_cmd::display_text(&dropped.rule);
                dropped.fix = crate::config_cmd::display_text(&dropped.fix);
            }
            if let Some(receipt) = &mut report.receipt {
                receipt.error = receipt
                    .error
                    .take()
                    .map(|e| crate::config_cmd::display_text(&e));
            }
            (
                UpEvent {
                    agent: agent.into(),
                    event: "turn".into(),
                    turn: Some(report),
                    wake: None,
                    paused: Vec::new(),
                    cooldown_secs: None,
                },
                None,
            )
        }
        Event::Turn(Err(e)) => (
            UpEvent {
                agent: agent.into(),
                event: "turn".into(),
                turn: None,
                wake: None,
                paused: Vec::new(),
                cooldown_secs: None,
            },
            Some(graph_error(e.clone())),
        ),
        Event::Trouble(e) => (
            UpEvent {
                agent: agent.into(),
                event: "trouble".into(),
                turn: None,
                wake: None,
                paused: Vec::new(),
                cooldown_secs: None,
            },
            Some(graph_error((*e).clone())),
        ),
        Event::Paused(threads, cooldown) => (
            UpEvent {
                agent: agent.into(),
                event: "paused".into(),
                turn: None,
                wake: None,
                paused: threads.to_vec(),
                cooldown_secs: cooldown.map(|c| c.as_secs()),
            },
            None,
        ),
        Event::Wake(report) => (
            UpEvent {
                agent: agent.into(),
                event: "wake".into(),
                turn: None,
                wake: Some((*report).clone()),
                paused: Vec::new(),
                cooldown_secs: None,
            },
            None,
        ),
        Event::Stopped => (
            UpEvent {
                agent: agent.into(),
                event: "stopped".into(),
                turn: None,
                wake: None,
                paused: Vec::new(),
                cooldown_secs: None,
            },
            None,
        ),
        Event::Manual => (
            UpEvent {
                agent: agent.into(),
                event: "manual".into(),
                turn: None,
                wake: None,
                paused: Vec::new(),
                cooldown_secs: None,
            },
            None,
        ),
    };
    let diag = diag.map(display_error);
    let waiting = data
        .wake
        .as_ref()
        .is_some_and(|wake| wake.status == receiver::WakeStatus::Waiting)
        .then(|| {
            Diagnostic::new(
                Code::RunUnknownAgent,
                Severity::Info,
                format!("no definition named {agent}; waiting for interactive registration"),
            )
            .with_hint(format!(
                "`{BIN} agents add {agent} --harness <harness> --role <role>` creates a headless agent"
            ))
        });
    let receipt_warning = data
        .turn
        .as_ref()
        .and_then(|turn| turn.receipt.as_ref())
        .and_then(|receipt| receipt_warning(agent, receipt))
        .map(|mut warning| {
            redact_diagnostic(&mut warning);
            warning
        });
    if json {
        let report = mdkg_api::Report {
            data: Some(&data),
            diagnostics: diag
                .iter()
                .map(|d| (*d.diagnostic).clone())
                .chain(waiting.iter().cloned())
                .chain(receipt_warning.iter().cloned())
                .collect(),
            failure: diag.as_ref().map(|d| d.kind),
            busy: false,
        };
        let envelope = mdkg_api::envelope::envelope("agents.up", report);
        println!("{}", serde_json::to_string(&envelope).unwrap_or_default());
        return;
    }
    match (&data.turn, &diag) {
        (Some(r), _) => run::print_turn(r),
        (None, Some(d)) => {
            print!("{}: ", safe(agent));
            output::eprint_diagnostic(&d.diagnostic);
        }
        (None, None) if data.wake.is_some() => {
            if let Some(w) = &data.wake {
                println!("{}: receiver {:?}", safe(agent), w.status);
            }
            if let Some(advice) = &waiting {
                output::eprint_diagnostic(advice);
            }
        }
        (None, None) if data.event == "stopped" => {
            println!("{}: stopped by agents stop; no more turns", safe(agent));
        }
        (None, None) if data.event == "manual" => {
            println!(
                "{}: manual trigger; `{} agents up {} --once` wakes it",
                safe(agent),
                crate::BIN,
                safe(agent)
            );
        }
        (None, None) => println!(
            "{}: loop guard paused {} thread(s) with mail waiting{}; `{BIN} agents resume {} --thread <thread>` lets one run (copy the thread from agents status); stop agents up before full recovery",
            safe(agent),
            data.paused.len(),
            data.cooldown_secs
                .map(|s| format!(", the first runs again in {s} s"))
                .unwrap_or_default(),
            safe(agent)
        ),
    }
}

/// A login's last limit reading, as one line: `limit claude: weekly 29%
/// used, resets <time> (allowed_warning; review-1 turn 5 at <time>)`.
fn limit_line(s: &mdkg_run::turn::limit::LoginStatus) -> String {
    let Some(k) = &s.last else {
        return format!(
            "limit {}: none ({})",
            s.login,
            s.reason.as_deref().unwrap_or("no reading")
        );
    };
    let r = &k.reading;
    let mut line = format!(
        "limit {}: {}",
        s.login,
        r.window.as_deref().unwrap_or("unnamed window")
    );
    if let Some(p) = r.used_pct {
        line.push_str(&format!(" {p}% used"));
    }
    if let Some(at) = &r.reset_at {
        line.push_str(&format!(", resets {at}"));
    }
    let status = if k.reached {
        "reached".to_string()
    } else {
        r.status.clone().unwrap_or_else(|| "read".into())
    };
    line.push_str(&format!(
        " ({status}; {} turn {} at {})",
        k.agent, k.turn, k.at
    ));
    line
}

/// This family's moved operations, through the registry's dispatcher:
/// the call runs the operation's one implementation, and the CLI keeps
/// only its text printers.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    use crate::dispatch::{run_as, run_stream};
    match op.name {
        "agents.status" => run_as::<
            mdkg_run::agents::status::StatusRequest,
            mdkg_run::agents::status::StatusData,
        >(op, matches, global, print_status),
        "agents.events" => run_as::<
            mdkg_run::agents::events::EventsRequest,
            mdkg_run::agents::events::EventsData,
        >(op, matches, global, events::print),
        "agents.stop" => run_as::<
            mdkg_run::agents::stop::StopRequest,
            mdkg_run::agents::stop::StopData,
        >(op, matches, global, print_stop),
        "agents.list" => run_as::<
            mdkg_api::agents::list::ListRequest,
            mdkg_api::agents::list::ListData,
        >(op, matches, global, print_list),
        "agents.turns" => run_as::<
            mdkg_run::agents::turns::TurnsRequest,
            mdkg_run::agents::turns::TurnsData,
        >(op, matches, global, turns::print),
        // With this CLI's calls registered for it, as for `install`.
        "agents.prepare" => {
            mdkg_run::host::register(run::HOST);
            run_as::<
                mdkg_run::agents::prepare::PrepareRequest,
                mdkg_run::agents::prepare::PrepareData,
            >(op, matches, global, |d: &PrepareData| {
                println!("{}", output::shown_path(&d.cwd.to_string_lossy()))
            })
        }
        "agents.use_key" => run_as::<
            mdkg_run::agents::use_key::UseKeyRequest,
            mdkg_run::agents::use_key::UseKeyData,
        >(op, matches, global, print_use_key),
        "agents.resume" => {
            let json = global.json;
            let mut report = crate::dispatch::report(op, matches, global);
            // The supervisor record locked before any recovery, on stderr
            // before the result or the error, as the command has always
            // shown it. A failed recovery answers it in its data, which
            // the CLI's failure envelope has never carried.
            if let Some(record) = report
                .data
                .as_ref()
                .and_then(|d| d.get("progress_before"))
                .filter(|r| !r.is_null())
            {
                eprintln!(
                    "{RECOVERY_METADATA}{}",
                    mdkg_session::digest::terminal_safe(&record.to_string())
                );
            }
            if report.failure.is_some() {
                report.data = None;
            }
            crate::dispatch::emit_as(op, &op.cli.join("."), json, report, print_resume)
        }
        // Through the handler the registry gives the operation, as every
        // interface runs it; the printers read its JSON.
        "agents.add" | "agents.edit" => crate::dispatch::run_body(
            op,
            crate::dispatch::request(op, matches),
            global,
            print_definition,
        ),
        "agents.rm" => crate::dispatch::run_body(
            op,
            crate::dispatch::request(op, matches),
            global,
            |d: &DefinitionData| {
                println!(
                    "removed {} ({})",
                    output::shown_path(&d.path.to_string_lossy()),
                    output::shown_path(&d.commit)
                )
            },
        ),
        "agents.events_follow" => {
            let mut printer = events::Follower::new(global.json);
            run_stream::<mdkg_run::agents::events::EventsRequest, _, _>(
                op,
                matches,
                global,
                &mut printer,
            )
        }
        "agents.logs" => {
            let mut printer = logs::Printer::new(global.json);
            run_stream::<mdkg_run::agents::logs::LogsRequest, _, _>(
                op,
                matches,
                global,
                &mut printer,
            )
        }
        _ => crate::dispatch::run(op, matches, global),
    }
}

/// `agents use-key` in text mode: the mark the next turn bills by, and
/// why no note woke the agent, when none could be sent.
fn print_use_key(d: &UseKeyData) {
    let safe = output::shown_path;
    println!(
        "{}: the next turn bills your API key ({})",
        safe(&d.agent),
        safe(&d.mark.to_string_lossy())
    );
    if let Some(p) = &d.note_problem {
        println!("  warning: no note was sent to wake the agent: {}", safe(p));
    }
}

/// `agents resume` in text mode: how many threads run again, the
/// recovery archive, and whether a receiver waits for its next prompt.
fn print_resume(d: &ResumeData) {
    let safe = output::shown_path;
    println!(
        "{}: {} thread(s) let run again",
        safe(&d.agent),
        d.resumed.len()
    );
    if let Some(archive) = &d.recovery_archive {
        println!("recovery archive: {}", safe(&archive.display().to_string()));
    }
    if d.waiting_for_prompt {
        println!("waiting for the next primary Codex prompt; no route selected");
    }
}

/// `agents add` and `edit` in text mode: the definition and its commit.
fn print_definition(d: &DefinitionData) {
    let safe = output::shown_path;
    println!(
        "{}: {} ({})",
        safe(&d.agent),
        safe(&d.path.to_string_lossy()),
        safe(&d.commit)
    )
}

/// `agents list` in text mode: one line an agent, and the settings'
/// warnings on stderr.
fn print_list(d: &ListData) {
    let safe = output::shown_path;
    let word = |v: serde_json::Result<serde_json::Value>| {
        v.ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    for a in &d.agents {
        let layers: Vec<String> = a
            .layers
            .iter()
            .map(|l| word(serde_json::to_value(l)))
            .collect();
        println!(
            "{}: defined in {}{}; layers {}{}{}",
            safe(&a.name),
            word(serde_json::to_value(a.defined_in)),
            if a.file_backed { " (its own file)" } else { "" },
            layers.join(", "),
            a.harness
                .as_deref()
                .map(|h| format!("; harness {}", safe(h)))
                .unwrap_or_default(),
            a.role
                .as_deref()
                .map(|r| format!("; role {}", safe(r)))
                .unwrap_or_default(),
        );
    }
    for w in &d.config_warnings {
        eprintln!("warning: {}", safe(w));
    }
}

/// A moved command reached its old arm: main dispatches it first, so this
/// never runs; it answers rather than panics.
fn moved_elsewhere(name: &str, json: bool) -> u8 {
    output::emit::<()>(
        name,
        json,
        Report::failed(GraphError::failure(
            Code::ApiUnsupported,
            format!("`{name}` runs through the registry's dispatcher"),
        )),
        |_| {},
    )
}

/// `agents stop` in text mode.
fn print_stop(d: &StopData) {
    for agent in &d.agents {
        println!(
            "{}: {}",
            output::shown_path(&agent.name),
            agent.state.replace('_', " ")
        );
    }
}

/// `agents status` in text mode.
fn print_status(d: &StatusData) {
    let safe = output::shown_path;
    for progress in &d.progress {
        // Its record's fields, nested by indent (Opus final on
        // a6ba7012).
        println!("progress {}:", safe(&progress.agent));
        if let Some(record) = &progress.record {
            for line in crate::entry::field_lines("    ", record) {
                println!("{line}");
            }
        }
        if progress.active {
            println!("  watch active");
        }
        if let Some(problem) = &progress.problem {
            println!("  {}", safe(problem));
        }
        if let Some(repair) = &progress.repair {
            println!("  {}", safe(repair));
        }
        if let Some(archive) = &progress.archive {
            println!(
                "  recovery archive: {}",
                safe(&archive.display().to_string())
            );
        }
    }
    for warning in &d.build_warnings {
        println!("warning: {}", safe(warning));
    }
    if let Some(wake) = &d.wake {
        println!("{}", safe(&wake.summary));
    }
    for limit in &d.limits {
        println!("{}", safe(&limit_line(limit)));
    }
    for problem in &d.limit_problems {
        println!("warning: limit reading: {}", safe(problem));
    }
    for warning in &d.config_warnings {
        println!("warning: {}", safe(warning));
    }
    if d.processes.is_empty() && d.build_warnings.is_empty() {
        println!("no build inventory yet");
    }
    for process in &d.processes {
        println!(
            "{:?} pid {}: mdkg {} at {}",
            process.kind,
            process.pid,
            safe(&process.build.version),
            safe(&process.build.commit)
        );
    }
    for a in &d.agents {
        let what = match (a.harness, a.role) {
            (Some(h), Some(r)) => format!("{} {}", h.as_str(), r.as_str()),
            _ if !a.known && !a.configured => "interactive receiver".into(),
            _ => "not made yet".into(),
        };
        println!(
            "{}: {}, {what}, {} turn(s), trigger {}{}",
            safe(&a.name),
            a.state,
            a.turns,
            match a.policy.trigger {
                mdkg_run::policy::Trigger::Mail => "mail",
                mdkg_run::policy::Trigger::Manual => "manual",
                mdkg_run::policy::Trigger::Later(_) => "(later)",
            },
            if a.paused.is_empty() {
                String::new()
            } else {
                format!(", {} thread(s) paused", a.paused.len())
            }
        );
        // The running turn, in every state (`draining` too),
        // so a long quiet turn never reads as a stuck lane.
        if let Some(t) = &a.current_turn {
            println!(
                "  turn {} running since {}{}{}{}",
                t.number,
                safe(&t.started_at),
                // Why a turn no mail started runs: a resume after a reload.
                t.cause
                    .as_deref()
                    .map(|c| format!(" ({})", safe(&c.replace('_', " "))))
                    .unwrap_or_default(),
                t.harness_pid
                    .map(|p| format!(", harness pid {p}"))
                    .unwrap_or_default(),
                t.last_output_at
                    .as_deref()
                    .map(|at| format!(", last output {}", safe(at)))
                    .unwrap_or_default()
            );
        }
        if let Some(r) = &a.refused {
            println!(
                "  refused: {} since {} ({} wake(s), last {}): {}",
                safe(&r.code),
                safe(&r.since),
                r.count,
                safe(&r.at),
                safe(&r.message)
            );
            if let Some(hint) = &r.hint {
                println!("    fix: {}", safe(hint));
            }
        }
        if let Some(line) = a.supervisor.as_ref().and_then(supervisor_build_line) {
            println!("  {}", safe(&line));
        }
        if let Some(w) = a.supervisor.as_ref().and_then(|s| s.sync_wait.as_ref()) {
            println!("  {}", safe(&sync_wait_line(w)));
        }
        if let Some(c) = &a.code_base {
            println!(
                "  code base: {} ahead, {} behind {}",
                c.ahead,
                c.behind,
                safe(&c.main_ref)
            );
        }
        if let Some(effective) = &a.effective {
            // One field a line, nested by indent, so each value
            // reads under its own field (Opus final on a6ba7012).
            println!("  effective:");
            let value = serde_json::to_value(effective).expect("effective agent");
            for line in crate::entry::field_lines("    ", &value) {
                println!("{line}");
            }
        }
        // The rule is the user's own config, escaped for the
        // terminal.
        for d in &a.dropped_allow {
            println!(
                "  warning: allow rule {} isn't passed to the agent: {}",
                safe(&d.rule),
                safe(&d.fix)
            );
        }
        if let Some(auth) = &a.auth {
            println!(
                "  auth: {}{}{}",
                auth.source,
                auth.method
                    .as_deref()
                    .map(|m| format!(" ({})", safe(m)))
                    .unwrap_or_default(),
                if auth.api_key_fallback {
                    if auth.key_in_keychain {
                        ", API key fallback on"
                    } else {
                        ", API key fallback on but no key in the Keychain"
                    }
                } else {
                    ""
                }
            );
        }
        if let Some(b) = &a.billing {
            println!("  billing: {}", safe(b));
        }
        println!(
            "  environment: {}",
            match a.env_mode {
                EnvMode::Allowlist => "allowlist",
                EnvMode::Inherit => "inherit (env.inherit: the launcher's whole environment)",
                EnvMode::Session => "session (an interactive receiver's own)",
            }
        );
        for t in &a.paused {
            println!("  paused: {}", safe(t));
        }
        if let Some(p) = &a.problem {
            println!("  can't run: {}", safe(p));
        }
    }
    for receiver in &d.receivers {
        let state = receiver.problem.as_deref().unwrap_or_else(|| {
            if d.agents
                .iter()
                .any(|a| a.name == receiver.actor && !a.paused.is_empty())
            {
                return "paused by loop guard";
            }
            match &receiver.route {
                Some(r) if r.suspended => "suspended; resume and send a primary prompt",
                Some(r) if r.observation_pending => "suspended; hook observation incomplete",
                Some(r) if r.session.is_none() => "waiting for a primary prompt",
                Some(r) if r.working => "working",
                Some(_) => "idle; wakes may continue after the TUI closes",
                None => "waiting for registration",
            }
        });
        println!("receiver {}: {}", safe(&receiver.actor), safe(state));
        if let Some(attempt) = receiver
            .route
            .as_ref()
            .and_then(|r| r.last_attempt.as_ref())
        {
            println!(
                "  last attempt through #{}: {:?}",
                attempt.through, attempt.delivery
            );
        }
    }
    if !d.threads.is_empty() {
        println!("threads:");
    }
    for t in &d.threads {
        println!(
            "  {} {} {}: {}{}, {}",
            safe(&t.actor),
            safe(&t.harness),
            safe(&t.session),
            match t.state {
                mdkg_run::hooks::ThreadState::Working => "working",
                mdkg_run::hooks::ThreadState::Idle => "idle",
            },
            if t.bound() { ", attached" } else { "" },
            safe(&t.cwd.display().to_string())
        );
    }
}

/// `agents up`: mdkg-run runs the supervisor's lifecycle
/// ([`mdkg_run::agents::up::up`]) with this CLI's calls, its graph sync,
/// its SIGTERM flag and socket, and its printers.
fn up(root: &Path, actor: Option<String>, a: &UpArgs) -> u8 {
    let json = a.json;
    let hold = |agents: Vec<String>| {
        crate::version::hold_process(root, mdkg_run::builds::Kind::Launcher, agents)
    };
    let graph_sync = |top: &Path, graph: &mdkg_api::graph_sync::GraphRef| -> Box<dyn GraphSync> {
        Box::new(Syncing {
            syncer: crate::graph::rows::Syncer::start(top, graph, json),
            json,
        })
    };
    let iface = Interface {
        host: run::HOST,
        caller: crate::caller(),
        build: crate::version::build(),
        wake_safety_poll: crate::dispatch::wake_safety_poll(),
        hold_process: &hold,
        graph_sync: &graph_sync,
        term: term_flag(),
        bell: term_bell(),
        show: if json { &JSON_LINES } else { &TEXT_LINES },
    };
    mdkg_run::agents::up::up(root, actor, &a.request(), &iface)
}

/// The launcher's graph sync ([`crate::graph::rows::Syncer`]) beside the
/// watch, after its first pull.
struct Syncing {
    syncer: crate::graph::rows::Syncer,
    json: bool,
}

impl GraphSync for Syncing {
    fn run(self: Box<Self>, top: &Path, drained: &std::sync::mpsc::Receiver<()>) {
        self.syncer.run(top, drained, self.json)
    }
}

/// How `agents up` prints: its events as text, or one JSON envelope a
/// line ([`emit_event`]), and a failure as [`failed`] shows it.
struct Lines {
    json: bool,
}

static TEXT_LINES: Lines = Lines { json: false };
static JSON_LINES: Lines = Lines { json: true };

impl Show for Lines {
    fn event(&self, agent: &str, event: &Event<'_>) {
        emit_event(agent, event, self.json)
    }
    fn out(&self, line: &str) {
        println!("{line}")
    }
    fn err(&self, line: &str) {
        eprintln!("{line}")
    }
    fn failed(&self, error: GraphError) -> u8 {
        failed(error, self.json)
    }
}

pub fn run(root: &Path, actor: Option<String>, c: &AgentsCommand) -> u8 {
    match c {
        // Run through the registry's dispatcher ([`run_moved`]), which
        // main reaches first; never here.
        AgentsCommand::Add(a) | AgentsCommand::Edit(a) => moved_elsewhere(c.name(), a.json),
        AgentsCommand::Rm { json, .. } => moved_elsewhere(c.name(), *json),
        AgentsCommand::Up(a) => up(root, actor, a),
        // Run through the registry's dispatcher ([`run_moved`]), which
        // main reaches first; never here.
        AgentsCommand::Status { json, .. } => moved_elsewhere(c.name(), *json),
        AgentsCommand::Events(a) => moved_elsewhere(c.name(), a.json),
        AgentsCommand::Logs(a) => moved_elsewhere(c.name(), a.json),
        AgentsCommand::Stop(a) => moved_elsewhere(c.name(), a.json),
        AgentsCommand::Turns(a) => moved_elsewhere(c.name(), a.json),
        AgentsCommand::List { json } => moved_elsewhere(c.name(), *json),
        AgentsCommand::Prepare { json, .. }
        | AgentsCommand::UseKey { json, .. }
        | AgentsCommand::Resume { json, .. } => moved_elsewhere(c.name(), *json),
    }
}

static TERM: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
    std::sync::OnceLock::new();

fn term_flag() -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    TERM.get_or_init(Default::default).clone()
}

/// A continuous `agents up` stops on SIGTERM by draining: its turns finish
/// first, and a second SIGTERM takes the default action at once. Called by
/// main before the command does anything, so no git it starts (startup's
/// included) is left running by a SIGTERM's default action.
pub(crate) fn register_term() {
    use signal_hook::{consts::SIGTERM, flag};
    let term = term_flag();
    if let Err(e) = flag::register_conditional_default(SIGTERM, term.clone())
        .and_then(|_| flag::register(SIGTERM, term))
    {
        eprintln!("warning: SIGTERM won't wait for turns to finish: {e}");
        return;
    }
    // Then the ring: the handler sets the flag above and sends one byte to
    // the watcher's socket, both safe in a signal handler; the watcher does
    // the rest, on its own thread. Without the socket, the watcher looks at
    // the flag every RELOAD_TICK.
    let bell = std::os::unix::net::UnixDatagram::pair().and_then(|(wait, ring)| {
        ring.set_nonblocking(true)?;
        signal_hook::low_level::pipe::register(SIGTERM, ring.try_clone()?)?;
        Ok(TermBell::new(wait, std::sync::Arc::new(ring)))
    });
    match bell {
        Ok(bell) => {
            let _ = TERM_BELL.set(bell);
        }
        Err(e) => eprintln!("warning: a SIGTERM is seen within 250 ms, not at once: {e}"),
    }
}

static TERM_BELL: std::sync::OnceLock<TermBell> = std::sync::OnceLock::new();

/// The watcher's socket, once [`register_term`] made it.
fn term_bell() -> Option<&'static TermBell> {
    TERM_BELL.get()
}

#[cfg(test)]
mod supervisor_build_tests {
    use super::supervisor_build_line;
    use mdkg_run::turn::observe::SupervisorView;
    use mdkg_session::builds::Build;

    fn build(commit: &str) -> Build {
        Build {
            version: "0.7.5".into(),
            commit: commit.into(),
            dirty: Some(false),
            built: "2026-11-13T00:00:00Z".into(),
        }
    }

    /// Text status names a running supervisor's recorded build and since
    /// when, and says `stale build` with the reader's build when they
    /// differ; a gone supervisor or a record without a build gets no line.
    #[test]
    fn text_status_names_the_running_build_and_a_stale_one() {
        let mut view = SupervisorView {
            supervisor_id: "s".into(),
            pid: 42,
            started_at: "2026-11-13T22:07:59.000Z".into(),
            build: Some(build("1111111")),
            build_since: Some("2026-11-14T01:40:31.000Z".into()),
            stale_build: None,
            state: "running".into(),
            counts: None,
            sync_wait: None,
        };
        view.compare_build(&build("1111111"));
        assert_eq!(
            supervisor_build_line(&view).as_deref(),
            Some("supervisor pid 42: mdkg 0.7.5 at 1111111 since 2026-11-14T01:40:31.000Z")
        );
        view.compare_build(&build("2222222"));
        assert_eq!(
            supervisor_build_line(&view).as_deref(),
            Some(
                "supervisor pid 42: mdkg 0.7.5 at 1111111 since 2026-11-14T01:40:31.000Z, stale build (this status runs 0.7.5 at 2222222)"
            )
        );
        view.build_since = None;
        view.stale_build = None;
        assert_eq!(
            supervisor_build_line(&view).as_deref(),
            Some("supervisor pid 42: mdkg 0.7.5 at 1111111")
        );
        view.state = "stale".into();
        assert_eq!(supervisor_build_line(&view), None);
        view.state = "running".into();
        view.build = None;
        assert_eq!(supervisor_build_line(&view), None);
    }
}
