//! `mdkg graph remote approve`, `graph sync`, `graph conflicts` and
//! `graph resolve`: their clap arguments and text printers. The
//! operations are the kernel's ([`mdkg_api::graph_sync`]), which the
//! registry's dispatcher runs.

use mdkg_api::graph_sync::{ApproveData, ConflictsData, ResolveData, SyncData};

use crate::output;

/// `mdkg graph remote` subcommands.
#[derive(Debug, clap::Subcommand)]
pub enum RemoteCommand {
    /// Approve graph.remote's destination, so graph pushes may go there
    /// (G23). Shows the remote, its remoteRef and its effective fetch and
    /// push destinations, and pins them in <git common dir>/mdkg/graph/remote.json.
    /// Only a person runs it, outside any agent turn; configuration alone
    /// never pushes. Run it again after changing the remote's URL or
    /// remoteRef.
    #[command(after_help = examples!("graph remote approve", "graph remote approve --dry-run --json"))]
    Approve {
        /// Show what would be pinned; pin nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Which side `graph resolve` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Take {
    Local,
    Remote,
}

/// Text output for `graph sync`.
pub fn print_sync(d: &SyncData) {
    let short = |s: &str| s.get(..12).unwrap_or(s).to_owned();
    if d.before == d.after {
        println!("graph {}: unchanged", short(&d.after));
    } else {
        println!("graph {} -> {}", short(&d.before), short(&d.after));
    }
    let remote = d.remote_tip.as_deref().map_or("none".into(), short);
    println!("remote {} {}: {remote}", d.remote, d.remote_ref);
    if d.pushed {
        println!("pushed");
    } else if d.ahead {
        println!("ahead of the remote; not pushed");
    }
}

/// Text output for `graph remote approve`.
pub fn print_approve(d: &ApproveData) {
    println!("graph remote: {} ({})", d.remote, d.remote_ref);
    for f in &d.fetch {
        println!("  fetch: {f}");
    }
    for p in &d.push {
        println!("  push:  {p}");
    }
    if d.code_remote {
        // Nothing records the setup, so a person reads this before
        // approving (design review minor 3).
        println!(
            "  this is your code's own remote: the graph ref goes where your code goes, with the \
             code's history in a personal (full-shape) graph. In a company repository, name a \
             graph remote of its own instead"
        );
    }
    if let Some(p) = &d.previous {
        println!("  changed since the last approval: {p}");
    }
    println!(
        "{}",
        if d.pinned {
            "approved"
        } else {
            "dry run: nothing pinned"
        }
    );
}

/// Text output for `graph conflicts`.
pub fn print_conflicts(d: &ConflictsData) {
    if d.conflicts.is_empty() {
        println!("no sync conflicts");
    }
    for c in &d.conflicts {
        println!(
            "{}  local={} remote={}  merge {}",
            output::shown_path(&c.path),
            c.local.as_deref().unwrap_or("none"),
            c.remote.as_deref().unwrap_or("none"),
            c.merge.get(..12).unwrap_or(&c.merge)
        );
    }
}

/// Text output for `graph resolve`.
pub fn print_resolve(d: &ResolveData) {
    println!(
        "{}: took the {} version{}",
        d.paths
            .iter()
            .map(|p| output::shown_path(p))
            .collect::<Vec<_>>()
            .join(", "),
        d.took,
        d.commit.as_deref().map_or(String::new(), |c| format!(
            " in {}",
            c.get(..12).unwrap_or(c)
        ))
    );
}
