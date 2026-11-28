//! `store snapshots` and `store restore`: the copies a store upgrade takes
//! of the coordinator store, and putting one back (orchestrator,
//! 2026-10-21, upgrade safety). The operations are
//! `mdkg_api::backup::snapshots_op` and `restore_op`, folder operations
//! run through the registry's dispatcher; this is their text.

use clap::Subcommand;
use mdkg_api::backup::{RestoreData, SnapshotsData};

#[derive(Debug, Subcommand)]
pub enum StoreCommand {
    /// List the copies of the coordinator store taken before upgrades and
    /// restores.
    #[command(after_help = examples!("store snapshots", "store snapshots --json"))]
    Snapshots {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Put a store copy back.
    ///
    /// Stop every process using the repository's store first: commands, the
    /// MCP server and the launcher.
    #[command(after_help = examples!("store restore <copy>"))]
    Restore {
        /// The copy: a path, or a file name beside the store.
        snapshot: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl StoreCommand {
    pub fn json(&self) -> bool {
        match self {
            StoreCommand::Snapshots { json } | StoreCommand::Restore { json, .. } => *json,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            StoreCommand::Snapshots { .. } => "store.snapshots",
            StoreCommand::Restore { .. } => "store.restore",
        }
    }
}

/// `store snapshots` or `store restore`, through the registry's
/// dispatcher, printing its text.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    use crate::dispatch::run_as;
    match op.name {
        "store.snapshots" => run_as::<
            mdkg_api::backup::SnapshotsRequest,
            mdkg_api::backup::SnapshotsData,
        >(op, matches, global, print_snapshots),
        "store.restore" => {
            run_as::<mdkg_api::backup::RestoreRequest, mdkg_api::backup::RestoreData>(
                op,
                matches,
                global,
                print_restore,
            )
        }
        _ => crate::dispatch::run(op, matches, global),
    }
}

fn print_snapshots(d: &SnapshotsData) {
    if d.snapshots.is_empty() {
        println!("no copies of {}", d.store);
    }
    for s in &d.snapshots {
        println!(
            "{} (schema {}, mail {}, {}{}{})",
            s.path,
            s.schema.as_deref().unwrap_or("?"),
            s.msg_schema.as_deref().unwrap_or("none"),
            s.written,
            if s.barrier.is_some() {
                ", plain fsync only"
            } else {
                ""
            },
            if s.restorable {
                ""
            } else {
                ", not this store's"
            }
        );
    }
}

fn print_restore(d: &RestoreData) {
    println!(
        "restored {} from {} ({} -> {}); the store as it was is at {}",
        d.store, d.restored_from, d.replaced, d.restored, d.previous
    );
}
