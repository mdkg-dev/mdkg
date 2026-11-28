//! `mdkg review rounds`: a node's review rounds as the round cap counts
//! them (`review.rounds`, P2CAP). Only its arguments: the registry's
//! generic dispatcher runs its row's handler and prints its envelope.

use clap::{Args, Subcommand};

#[derive(Debug, Subcommand)]
pub enum ReviewCommand {
    /// A node's review rounds as the round cap counts them: its code
    /// rounds, its verify rounds (never counted), persons' overrides, the
    /// graph's cap (`coordination.reviews.round_cap`, default 2) and
    /// whether another code round opens now. The same rule a review
    /// request is refused by (`entry.round_cap`).
    Rounds(RoundsArgs),
}

#[derive(Debug, Args)]
pub struct RoundsArgs {
    /// The node: an id, a qid or a unique prefix.
    pub node: String,
    /// Print one JSON envelope.
    #[arg(long)]
    pub json: bool,
}

impl ReviewCommand {
    pub fn name(&self) -> &'static str {
        "review.rounds"
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Rounds(args) => args.json,
        }
    }
}
