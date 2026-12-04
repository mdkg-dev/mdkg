//! Coordinator snapshot commands. Their folder operations run through
//! the kernel registry's dispatcher.

use clap::Subcommand;
use mdkg_api::backup::{
    RestoreData, SnapshotData, SnapshotRequest, SnapshotsData, VerifySnapshotRequest,
};

#[derive(Debug, Subcommand)]
pub enum StoreCommand {
    /// Capture a standalone coordinator snapshot into a new local file.
    Snapshot {
        destination: String,
        #[arg(long)]
        json: bool,
    },
    /// Verify the integrity and recorded log head of a closed snapshot.
    Verify {
        snapshot: String,
        #[arg(long)]
        json: bool,
    },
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
            StoreCommand::Snapshot { json, .. }
            | StoreCommand::Verify { json, .. }
            | StoreCommand::Snapshots { json }
            | StoreCommand::Restore { json, .. } => *json,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            StoreCommand::Snapshot { .. } => "store.snapshot",
            StoreCommand::Verify { .. } => "store.verify",
            StoreCommand::Snapshots { .. } => "store.snapshots",
            StoreCommand::Restore { .. } => "store.restore",
        }
    }
}

/// Prints the store operation's reply through the registry dispatcher.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    use crate::dispatch::run_as;
    match op.name {
        "store.snapshot" => {
            run_as::<SnapshotRequest, SnapshotData>(op, matches, global, print_head)
        }
        "store.verify" => {
            run_as::<VerifySnapshotRequest, SnapshotData>(op, matches, global, print_head)
        }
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

fn print_head(data: &SnapshotData) {
    println!(
        "{} · store {} · seq {} · {}",
        data.path, data.store, data.seq, data.hash
    );
    if data.barrier.as_deref() == Some("fsync") {
        println!("snapshot published with plain fsync only");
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
