//! `agents turns <agent>`'s arguments and text: the operation is
//! [`mdkg_run::agents::turns`], run through the registry's dispatcher.

use clap::Args;

use crate::output::shown_path as safe;

pub use mdkg_run::agents::turns::TurnsData;

#[derive(Debug, Args)]
pub struct TurnsArgs {
    /// The agent's name.
    pub agent: String,
    /// At most this many turns, newest first (default 50, at most 500).
    #[arg(long)]
    pub limit: Option<usize>,
    /// Only turns numbered below N: pass the last page's `next_before`.
    #[arg(long, conflicts_with = "turn")]
    pub before: Option<u64>,
    /// Only turn number N.
    #[arg(long)]
    pub turn: Option<u64>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// `agents turns` in text mode: one line a turn, and where the next page
/// starts.
pub(super) fn print(d: &TurnsData) {
    for t in &d.turns {
        println!(
            "{} {} {} {}",
            t.number,
            safe(&t.turn_id),
            safe(&t.started),
            safe(t.outcome.as_deref().unwrap_or(&t.state))
        );
    }
    if let Some(n) = d.next_before {
        println!("more: --before {n}");
    }
}
