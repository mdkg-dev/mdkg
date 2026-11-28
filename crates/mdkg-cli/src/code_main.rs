//! `mdkg main`: its arguments and text. The operations are
//! `mdkg_api::code_main`.

use clap::Subcommand;

pub use mdkg_api::code_main::{ContainsData, ObserveData, ReceiptData, WaveData};

use crate::output;

#[derive(Debug, Subcommand)]
pub enum MainCommand {
    /// Record where the code base ref is now: its new commits and the
    /// nodes their `Task:` trailers name.
    #[command(after_help = examples!("main observe", "main observe --json"))]
    Observe {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Whether code main has these commits, or commits whose `Task:`
    /// trailers name these nodes, from its last observation.
    #[command(after_help = examples!(
        "main contains --commit <full-sha>",
        "main contains --task task-<uuid> --json"
    ))]
    Contains {
        /// A full commit id (repeatable).
        #[arg(long, value_name = "SHA")]
        commit: Vec<String>,
        /// A node id named by `Task:` trailers (repeatable).
        #[arg(long, value_name = "ID")]
        task: Vec<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Record a wave's receipt, as a coordinator: the main commit it
    /// started from and the head main took. The close gate covers a
    /// commit naming a wave only when its receipt holds it.
    #[command(after_help = examples!(
        "main wave 076b65 --base <full-sha> --head <full-sha> --as orchestrator",
        "main wave 076b65 --base <full-sha> --head <full-sha> --commit <full-sha> --json"
    ))]
    Wave {
        /// The wave's name (`integrate/wave-<name>`, its `Wave:` lines).
        wave: String,
        /// The main commit the wave started from.
        #[arg(long, value_name = "SHA")]
        base: String,
        /// The head main took from the wave.
        #[arg(long, value_name = "SHA")]
        head: String,
        /// A commit the wave made off its head's first-parent line, such as
        /// a fix on a lane branch (repeatable).
        #[arg(long, value_name = "SHA")]
        commit: Vec<String>,
        /// Report the proposed receipt or refusal without writing.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Read a wave's receipt back by its name, writing nothing: its base,
    /// head, listed commits and record, or that none is recorded.
    #[command(after_help = examples!(
        "main receipt 076b65",
        "main receipt 076b65 --read-only --json"
    ))]
    Receipt {
        /// The wave's name, exactly as its receipt was recorded.
        wave: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl MainCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Observe { .. } => "main.observe",
            Self::Contains { .. } => "main.contains",
            Self::Wave { .. } => "main.wave",
            Self::Receipt { .. } => "main.receipt",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Observe { json }
            | Self::Contains { json, .. }
            | Self::Wave { json, .. }
            | Self::Receipt { json, .. } => *json,
        }
    }
}

fn print_observe(d: &ObserveData) {
    if let Some(r) = &d.rebuilt {
        println!(
            "rebuilt the projection from {} records in {} ms: {} commits",
            r.records, r.ms, r.rows
        );
    }
    if d.caught_up > 0 {
        println!("applied {} records another writer left", d.caught_up);
    }
    let change = match d.change {
        mdkg_api::code_main::Change::Unchanged => "unchanged",
        mdkg_api::code_main::Change::Advanced => "advanced",
        mdkg_api::code_main::Change::Rewritten => "rewritten",
    };
    println!(
        "{} {change} at {}: {} commits, {} tasks added",
        d.ref_name, d.tip, d.commits, d.tasks
    );
}

fn print_contains(d: &ContainsData) {
    println!("{} observed at {}", d.ref_name, d.observed_tip);
    for c in &d.commits {
        println!("{} {}", c.commit, if c.contained { "yes" } else { "no" });
    }
    for t in &d.tasks {
        println!("{} {}", t.task, if t.contained { "yes" } else { "no" });
    }
}

fn print_wave(d: &WaveData) {
    let what = match (d.dry_run, d.changed) {
        (true, true) => "would be recorded",
        (true, false) => "would be unchanged",
        (false, true) => "recorded",
        (false, false) => "unchanged",
    };
    let seq = d
        .seq
        .map_or_else(String::new, |seq| format!(" (seq {seq})"));
    println!(
        "wave {} {what}: {}..{}, {} listed commits{seq}",
        d.wave,
        d.base,
        d.head,
        d.commits.len()
    );
    if d.dry_run {
        println!("  actor: {}", d.actor);
        for commit in &d.commits {
            println!("  {commit}");
        }
    }
}

fn print_receipt(d: &ReceiptData) {
    match &d.receipt {
        Some(r) => {
            println!(
                "wave {}: {}..{}, {} listed commits (seq {}, recorded {} by {})",
                d.wave,
                r.base,
                r.head,
                r.commits.len(),
                r.seq,
                r.recorded_at,
                r.actor
            );
            for c in &r.commits {
                println!("  {c}");
            }
        }
        None => println!("wave {}: no receipt recorded", d.wave),
    }
}

/// Runs a moved `main` command through the registry's operation.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    command: &MainCommand,
) -> u8 {
    match command {
        MainCommand::Observe { .. } => crate::dispatch::run_as::<
            mdkg_api::code_main::ObserveRequest,
            mdkg_api::code_main::ObserveData,
        >(op, matches, global, print_observe),
        MainCommand::Contains { .. } => crate::dispatch::run_as::<
            mdkg_api::code_main::ContainsRequest,
            mdkg_api::code_main::ContainsData,
        >(op, matches, global, print_contains),
        MainCommand::Wave { .. } => crate::dispatch::run_as::<
            mdkg_api::code_main::WaveRequest,
            mdkg_api::code_main::WaveData,
        >(op, matches, global, print_wave),
        MainCommand::Receipt { .. } => crate::dispatch::run_as::<
            mdkg_api::code_main::ReceiptRequest,
            mdkg_api::code_main::ReceiptData,
        >(op, matches, global, print_receipt),
    }
}

/// The moved command reached its old arm: main dispatches it first, so
/// this never runs; it answers rather than panics.
pub(crate) fn moved_elsewhere(command: &MainCommand) -> u8 {
    let name = command.name();
    output::emit::<()>(
        name,
        command.json(),
        output::Report::failed(mdkg_api::GraphError::failure(
            mdkg_api::Code::ApiUnsupported,
            format!("`{name}` runs through the registry's dispatcher"),
        )),
        |_| {},
    )
}
