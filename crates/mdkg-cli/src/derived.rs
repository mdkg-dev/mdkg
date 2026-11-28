//! `mdkg index`: its arguments and text. The index and both operations
//! are `mdkg_api::derived`.

use std::time::Instant;

use clap::Subcommand;

pub use mdkg_api::derived::IndexData;

use crate::output;

#[derive(Debug, Subcommand)]
pub enum IndexCommand {
    /// Drop the derived index and build it again from the graph.
    #[command(after_help = examples!("index rebuild", "index rebuild --verbose"))]
    Rebuild {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Also print how long it took, on stderr.
        #[arg(long)]
        verbose: bool,
    },
    /// Bring the index up to date and say where it is and what it holds.
    #[command(after_help = examples!("index status", "index status --json"))]
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Also print how long it took, on stderr.
        #[arg(long)]
        verbose: bool,
    },
}

impl IndexCommand {
    /// The output's schema name: one per subcommand.
    pub fn name(&self) -> &'static str {
        match self {
            IndexCommand::Rebuild { .. } => "index.rebuild",
            IndexCommand::Status { .. } => "index.status",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            IndexCommand::Rebuild { json, .. } | IndexCommand::Status { json, .. } => *json,
        }
    }
}

/// Runs `index status` or `index rebuild` through the registry's
/// operation, with its text and `--verbose`'s timing.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    command: &IndexCommand,
) -> u8 {
    use IndexCommand::{Rebuild, Status};
    let started = Instant::now();
    let code = match command {
        Rebuild { .. } => crate::dispatch::run_as::<
            mdkg_api::derived::StatusRequest,
            mdkg_api::derived::IndexData,
        >(op, matches, global, print),
        Status { .. } => crate::dispatch::run_as::<
            mdkg_api::derived::StatusRequest,
            mdkg_api::derived::IndexData,
        >(op, matches, global, print),
    };
    // A timing would make the output differ run to run: keep the output
    // deterministic by sending timings to stderr only when asked for.
    if matches!(
        command,
        Rebuild { verbose: true, .. } | Status { verbose: true, .. }
    ) {
        eprintln!("took: {} ms", started.elapsed().as_millis());
    }
    code
}

/// `index status` and `index rebuild` in text mode.
fn print(d: &IndexData) {
    match &d.path {
        Some(p) => println!("index: {}", output::shown_path(p)),
        None => println!("index: in memory"),
    }
    println!(
        "nodes: {} ({} added, {} updated, {} removed, {} unchanged){}",
        d.index.nodes,
        d.sync.added,
        d.sync.updated,
        d.sync.removed,
        d.sync.unchanged,
        if d.sync.rebuilt { ", rebuilt" } else { "" }
    );
    println!("edges: {}", d.index.edges);
}
