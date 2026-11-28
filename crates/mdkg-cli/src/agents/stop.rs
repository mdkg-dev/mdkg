//! `agents stop --drain` and `--now` (API v1 A18): the command's arguments. The stop
//! and its in-a-turn guard are the kernel's (`mdkg_run::agents::stop`).

use clap::Args;
use mdkg_run::agents::stop as api;

pub use api::StopData;

#[derive(Debug, Args)]
pub struct StopArgs {
    /// The agents to stop.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub agents: Vec<String>,
    /// Every agent a running supervisor runs.
    #[arg(long)]
    pub all: bool,
    /// Let a turn in flight finish, then admit no more.
    #[arg(long)]
    pub drain: bool,
    /// Interrupt the turn in flight: SIGINT to its harness, then SIGTERM to
    /// the harness's process group after 60 s. The turn is recorded as
    /// stopped, the agent's clean path leases are released and those with
    /// uncommitted changes kept and named, then the agent stops.
    #[arg(long)]
    pub now: bool,
    /// Wait up to this many seconds for each agent to stop; exits 6 if a
    /// turn is still running then.
    #[arg(long)]
    pub wait: Option<u64>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}
