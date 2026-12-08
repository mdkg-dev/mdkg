//! The CLI arguments and text output for work localization.

use crate::output;
use clap::{ArgGroup, Args, Subcommand};

#[derive(Debug, Subcommand)]
pub enum WorkCommand {
    /// Move work definitions beside the store, preserving their ids.
    #[command(after_help = examples!(
        "work localize --dry-run",
        "work localize --apply sha256:<plan-hash>"
    ))]
    Localize(LocalizeArgs),
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("mode").required(true).args(["dry_run", "apply"])))]
pub struct LocalizeArgs {
    /// Check references and print the conversion plan without writing.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Apply the exact plan from --dry-run; repeat to finish an interruption.
    #[arg(long, value_name = "PLAN_HASH")]
    apply: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

impl WorkCommand {
    pub fn name(&self) -> &'static str {
        "work.localize"
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Localize(a) => a.json,
        }
    }
}

pub(crate) fn print_localize(d: &mdkg_api::work::LocalizeData) {
    if d.already_local {
        println!("work is already local");
    } else {
        println!(
            "{} {} work nodes",
            if d.applied {
                "localized"
            } else {
                "would localize"
            },
            d.nodes.len()
        );
        for n in &d.nodes {
            println!(
                "{}",
                output::shown_path(&format!("{}: {} -> {}", n.id, n.from, n.to))
            );
        }
    }
    println!("plan: {}", d.plan);
    if let Some(commit) = &d.commit {
        println!("commit: {commit}");
    }
    if let Some(backup) = &d.backup {
        println!("backup: {}", output::shown_path(backup));
    }
}
