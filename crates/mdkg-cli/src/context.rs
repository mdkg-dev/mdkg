//! `mdkg context`: its arguments and text. The operations (show the
//! session context, pin a node into it, unpin one, render AGENTS.md's
//! block) are `mdkg_api::context`.

use clap::Subcommand;
use mdkg_api::context::{ChangeData, Pin, RenderData, ShowData};

use crate::output;

#[derive(Debug, Subcommand)]
pub enum ContextCommand {
    /// Show the session context: the rulings and working practices in
    /// force, as AGENTS.md's session-context block holds them.
    ///
    /// The pins are the project config's `context.session`, in order; a
    /// config without it shows nothing. Reads the graph's files only.
    #[command(after_help = examples!("context show", "context show --read-only --json"))]
    Show {
        /// Include global pins and pins matching these scopes (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',')]
        scope: Vec<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Pin a committed node of this graph into the session context, with
    /// exactly one lifetime.
    ///
    /// Committed as `config set` commits the config; AGENTS.md's
    /// session-context block is rewritten. A pin by a person stands as
    /// their ruling: their coordinator records it, outside every agent's
    /// turn, with their words (--ruling). A pin with no lifetime, a past
    /// --until, a node of another graph or not committed, a stale node, or
    /// one that takes the render over its size limit is refused, and
    /// nothing is written.
    #[command(after_help = examples!(
        "context pin <id> --by human:alice --permanent --ruling \"<their words>\"",
        "context pin <id> --by orchestrator --until <future-YYYY-MM-DD>"
    ))]
    Pin {
        /// Visibility: global (default), orchestrator, repo:<name>, tag:<tag>, or task:<id>.
        #[arg(long, value_delimiter = ',')]
        scope: Vec<String>,
        /// Render safety pins before normal pins (safety requires human ruling authority).
        #[arg(long, value_parser = ["safety", "normal"])]
        priority: Option<String>,
        /// The node's id (or a unique id prefix).
        id: String,
        /// Who pins it: a person (`human:<name>`) or an agent.
        #[arg(long)]
        by: String,
        /// The last day it's in force (YYYY-MM-DD, UTC).
        #[arg(long)]
        until: Option<String>,
        /// In force until it's unpinned.
        #[arg(long)]
        permanent: bool,
        /// With --by human:<name>: their words, as they gave them.
        #[arg(long)]
        ruling: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a pin from the session context, and rewrite AGENTS.md's
    /// block.
    ///
    /// A pin by a person is their ruling: their coordinator removes it,
    /// outside every agent's turn, with their words (--ruling).
    #[command(after_help = examples!(
        "context unpin <id>",
        "context unpin <id> --ruling \"<their words>\""
    ))]
    Unpin {
        /// The pinned node's id (or a prefix only one pin's id has).
        id: String,
        /// For a pin by a person: their words, as they gave them.
        #[arg(long)]
        ruling: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove expired, accepted-superseded, and missing pins and refresh context files.
    ///
    /// Honors ruling authority on `human:*` pins: without `--ruling` from a
    /// coordinator outside turns, prunable `human:*` pins are skipped with a
    /// `context.not_ruled` warning.
    #[command(after_help = examples!(
        "context prune",
        "context prune --ruling \"<their words>\""
    ))]
    Prune {
        /// For pruning `human:*` ruling pins: their words, recorded by a coordinator outside turns.
        #[arg(long)]
        ruling: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Render global pins in AGENTS.md and commit scoped files in .mdkg/context.
    ///
    /// Writes only between the `mdkg:context` markers AGENTS.md already
    /// has. Safety pins come first. Each scoped file is stamped with the
    /// generated header and listed in index.md.
    #[command(after_help = examples!("context render", "context render --check"))]
    Render {
        /// Write nothing; exit non-zero if any generated file or AGENTS.md differs.
        #[arg(long)]
        check: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl ContextCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Show { .. } => "context.show",
            Self::Pin { .. } => "context.pin",
            Self::Unpin { .. } => "context.unpin",
            Self::Prune { .. } => "context.prune",
            Self::Render { .. } => "context.render",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Show { json, .. }
            | Self::Pin { json, .. }
            | Self::Unpin { json, .. }
            | Self::Prune { json, .. }
            | Self::Render { json, .. } => *json,
        }
    }

    /// Commands that change committed config or scope documents.
    pub fn writes(&self) -> bool {
        matches!(
            self,
            Self::Pin { .. }
                | Self::Unpin { .. }
                | Self::Prune { .. }
                | Self::Render { check: false, .. }
        )
    }
}

/// Runs a `context` command through the registry's operation.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    command: &ContextCommand,
) -> u8 {
    use crate::dispatch::run_decoded as run;
    match command {
        ContextCommand::Show { .. } => run(op, matches, global, print_show),
        ContextCommand::Pin { .. }
        | ContextCommand::Unpin { .. }
        | ContextCommand::Prune { .. } => run(op, matches, global, print_change),
        ContextCommand::Render { .. } => run(op, matches, global, print_render),
    }
}

/// The render, byte for byte as AGENTS.md's block holds it.
fn print_show(d: &ShowData) {
    print!("{}", d.text);
}

fn print_change(d: &ChangeData) {
    let what = match d.config.as_ref().and_then(|c| c.commit.as_ref()) {
        Some(commit) => format!("committed {commit}"),
        None => "unchanged".to_owned(),
    };
    match &d.pin {
        Some(pin) => println!("{} {}: {what}", pin.id, lifetime(pin)),
        None => println!("session context {what}"),
    }
    if let Some(a) = &d.agents_md {
        match &a.reason {
            Some(why) => println!(
                "{} {}: {}",
                output::shown_path(&a.path),
                a.action,
                output::shown_path(why)
            ),
            None => println!("{} {}", output::shown_path(&a.path), a.action),
        }
    }
}

fn lifetime(pin: &Pin) -> String {
    match &pin.until {
        Some(until) => format!("until {until}"),
        None => "permanent".to_owned(),
    }
}

fn print_render(d: &RenderData) {
    match &d.agents_md {
        Some(a) => println!("{} {}", output::shown_path(&a.path), a.action),
        None => println!("no context.session: nothing rendered"),
    }
}
