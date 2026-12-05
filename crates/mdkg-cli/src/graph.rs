//! `mdkg graph`: refs, backrefs, the ready set, the critical path to a
//! goal and a commit range's changed paths; and graph.remote sync (`remote approve`, `sync`, `conflicts`,
//! `resolve`, in [`sync`]).

pub mod rows;
pub mod sync;

use clap::Subcommand;

use crate::output;
use crate::read;

pub use mdkg_api::walks::{CriticalPathData, EdgesData, ReadyData};

#[derive(Debug, Subcommand)]
pub enum GraphCommand {
    /// List the nodes a node points at (its edge fields and refs).
    #[command(after_help = examples!("graph refs <id>", "graph refs <id> --json"))]
    Refs {
        /// A full id, a unique id prefix or a title fragment.
        node: String,
        /// Workspace hint.
        #[arg(long)]
        ws: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the nodes that point at a node.
    #[command(after_help = examples!("graph backrefs <id>"))]
    Backrefs {
        /// A full id, a unique id prefix or a title fragment.
        node: String,
        /// Workspace hint.
        #[arg(long)]
        ws: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// List work items ready to start: a ready status and nothing open
    /// blocking them, in the order `next` picks.
    #[command(after_help = examples!("graph ready", "graph ready --limit 5 --json"))]
    Ready {
        /// At most this many (default: all).
        #[arg(long, allow_negative_numbers = true)]
        limit: Option<i64>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve graph.remote's destination for graph pushes (a person,
    /// outside any agent turn).
    #[command(subcommand)]
    Remote(sync::RemoteCommand),
    /// Pull the graph ref from graph.remote and, once the destination is
    /// approved, push it: one explicit refspec for remoteRef, never a code
    /// branch. Unapproved, it neither pulls nor pushes, and says how to
    /// approve (`graph remote approve`). A person runs it, outside any agent turn;
    /// `agents up` pulls and pushes on its own timers.
    #[command(after_help = examples!("graph sync", "graph sync --no-push --json", "graph sync --accept-rewrite"))]
    Sync {
        /// Pull only.
        #[arg(long)]
        no_push: bool,
        /// Accept a remote graph ref that was rewritten (it no longer
        /// descends from the tip this clone last accepted).
        #[arg(long)]
        accept_rewrite: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the paths a graph sync merge took the remote's version of.
    #[command(after_help = examples!("graph conflicts", "graph conflicts --json"))]
    Conflicts {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Settle sync conflicts: publish the local or the remote version of
    /// each path on the graph ref, in one commit, and clear their entries.
    #[command(after_help = examples!(
        "graph resolve .mdkg/work/fix-login.md --take local",
        "graph resolve .mdkg/work/old.md .mdkg/work/new.md --take local"
    ))]
    Resolve {
        /// The conflicted paths, as `graph conflicts` lists them. Paths of
        /// one change (a rename's old and new path) settle together.
        #[arg(required = true)]
        paths: Vec<String>,
        /// Which version to keep.
        #[arg(long, value_enum)]
        take: sync::Take,
        /// The merge commit whose conflicts to settle (at least 7 hex
        /// digits), as `graph conflicts` lists it. Needed when a path has
        /// more than one open conflict.
        #[arg(long)]
        merge: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Commit exactly the named graph files of the graph checkout, under
    /// the graph writer's lock (checkout mode). The checkout may hold
    /// tracked changes only to those files; untracked files are left
    /// alone. A file that's gone is committed as deleted.
    #[command(after_help = examples!(
        "graph commit .mdkg/work/fix-login.md -m \"graph: fix-login notes\"",
        "graph commit .mdkg/agents/reviewer.json .mdkg/work/old.md -m \"graph: tidy\" --json"
    ))]
    Commit {
        /// The files, relative to the graph checkout, each under `.mdkg/`.
        #[arg(required = true)]
        paths: Vec<String>,
        /// The commit message.
        #[arg(long, short = 'm')]
        message: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Keep main and the graph checkout's branch on one line of history
    /// (checkout mode): fast-forward whichever is behind. When they've
    /// diverged and no file changed on both sides, merge main into the
    /// graph branch and fast-forward main to the merge. Never forces; a
    /// file changed on both sides refuses and changes nothing.
    #[command(after_help = examples!(
        "graph sync-checkout",
        "graph sync-checkout --only-mdkg --json"
    ))]
    SyncCheckout {
        /// Move main only by files under `.mdkg/`: when main would gain
        /// any other file, refuse, naming them, and change nothing.
        #[arg(long)]
        only_mdkg: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Migrate the local graph branch ref (default: `refs/heads/mdkg-sync`)
    /// with a durable crash-replay journal. Never mutates remotes.
    #[command(after_help = examples!(
        "graph migrate-ref --dry-run",
        "graph migrate-ref",
        "graph migrate-ref --to refs/heads/mdkg-sync --json"
    ))]
    MigrateRef {
        /// Target full branch ref under `refs/heads/` (default: `refs/heads/mdkg-sync`).
        #[arg(long)]
        to: Option<String>,
        /// Show the migration plan without creating files or changing Git refs/config.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the longest chain of unfinished work a goal waits on.
    #[command(after_help = examples!("graph critical-path", "graph critical-path <goal-id>"))]
    CriticalPath {
        /// The goal (default: the active goal).
        goal: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the paths a commit range changes, as `git diff --name-only
    /// --no-renames <base> <head>` does, sorted, read with no git process.
    /// Each commit is a full id or a full ref name (refs/...); anything
    /// else is refused. A repository with replace refs or grafts, or a
    /// shallow clone, is refused too.
    #[command(after_help = examples!(
        "graph changed-paths refs/heads/main refs/heads/topic --three-dot",
        "graph changed-paths <full-commit-id> <full-commit-id> --json"
    ))]
    ChangedPaths {
        /// The range's start: a full commit id or a full ref name.
        base: String,
        /// The range's end: a full commit id or a full ref name.
        head: String,
        /// Compare head with the merge base of the two (`base...head`).
        #[arg(long)]
        three_dot: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl GraphCommand {
    /// The output's schema name: one per subcommand.
    pub fn name(&self) -> &'static str {
        match self {
            GraphCommand::Refs { .. } => "graph.refs",
            GraphCommand::Backrefs { .. } => "graph.backrefs",
            GraphCommand::Ready { .. } => "graph.ready",
            GraphCommand::CriticalPath { .. } => "graph.critical-path",
            GraphCommand::ChangedPaths { .. } => "graph.changed-paths",
            GraphCommand::Remote(sync::RemoteCommand::Approve { .. }) => "graph.remote.approve",
            GraphCommand::Sync { .. } => "graph.sync",
            GraphCommand::Conflicts { .. } => "graph.conflicts",
            GraphCommand::Resolve { .. } => "graph.resolve",
            GraphCommand::Commit { .. } => "graph.commit",
            GraphCommand::SyncCheckout { .. } => "graph.sync-checkout",
            GraphCommand::MigrateRef { .. } => "graph.migrate-ref",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            GraphCommand::Refs { json, .. }
            | GraphCommand::Backrefs { json, .. }
            | GraphCommand::Ready { json, .. }
            | GraphCommand::CriticalPath { json, .. }
            | GraphCommand::ChangedPaths { json, .. }
            | GraphCommand::Remote(sync::RemoteCommand::Approve { json, .. })
            | GraphCommand::Sync { json, .. }
            | GraphCommand::Conflicts { json }
            | GraphCommand::Resolve { json, .. }
            | GraphCommand::Commit { json, .. }
            | GraphCommand::SyncCheckout { json, .. }
            | GraphCommand::MigrateRef { json, .. } => *json,
        }
    }
}

/// `graph refs` and `graph backrefs` in text mode.
fn print_edges(d: &EdgesData) {
    println!("{}", read::card(&d.node));
    for e in &d.edges {
        let what = match (&e.title, &e.status) {
            (Some(t), Some(s)) => format!("{s} | {t}"),
            (Some(t), None) => t.clone(),
            _ => "(not in this graph)".into(),
        };
        // A ref target is the node's own text (a URI can carry
        // controls): escaped with the rest (SEC2).
        println!(
            "{}",
            output::shown_path(&format!("  {} -> {} | {what}", e.kind, e.id))
        );
    }
}

/// Runs a graph command through the registry's operation, with its text
/// printer: every `graph` command is one.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    use crate::dispatch::{run_as, run_decoded};
    match op.name {
        "graph.refs" => run_as::<mdkg_api::walks::EdgesRequest, mdkg_api::walks::EdgesData>(
            op,
            matches,
            global,
            print_edges,
        ),
        "graph.backrefs" => run_as::<mdkg_api::walks::EdgesRequest, mdkg_api::walks::EdgesData>(
            op,
            matches,
            global,
            print_edges,
        ),
        "graph.ready" => run_as::<mdkg_api::walks::ReadyRequest, mdkg_api::walks::ReadyData>(
            op,
            matches,
            global,
            print_ready,
        ),
        "graph.critical_path" => run_as::<
            mdkg_api::walks::CriticalPathRequest,
            mdkg_api::walks::CriticalPathData,
        >(op, matches, global, print_critical_path),
        "graph.changed_paths" => run_as::<
            mdkg_api::changes::ChangedPathsRequest,
            mdkg_api::changes::ChangedPathsData,
        >(op, matches, global, print_changed_paths),
        "graph.commit" => run_as::<
            mdkg_api::graph_write::CommitRequest,
            mdkg_api::graph_write::CommitData,
        >(op, matches, global, print_commit),
        "graph.checkout_sync" => run_as::<
            mdkg_api::graph_write::CheckoutSyncRequest,
            mdkg_api::graph_write::CheckoutSyncData,
        >(op, matches, global, print_checkout_sync),
        "graph.migrate_ref" => run_as::<
            mdkg_api::graph_migrate::MigrateRefRequest,
            mdkg_api::graph_migrate::MigrateRefData,
        >(op, matches, global, print_migrate_ref),
        "graph.remote_approve" => run_decoded(op, matches, global, sync::print_approve),
        "graph.sync" => run_decoded(op, matches, global, sync::print_sync),
        "graph.conflicts" => run_decoded(op, matches, global, sync::print_conflicts),
        "graph.resolve" => run_decoded(op, matches, global, sync::print_resolve),
        _ => crate::dispatch::run(op, matches, global),
    }
}

/// `graph ready` in text mode.
fn print_ready(d: &ReadyData) {
    for (i, n) in d.nodes.iter().enumerate() {
        println!("{:>3}. {}", i + 1, read::card(n));
    }
    eprintln!("count: {}", d.count);
    crate::write::passed_over_text(&d.passed_over);
}

/// `graph critical-path` in text mode.
fn print_critical_path(d: &CriticalPathData) {
    println!("{}", read::card(&d.goal));
    println!(
        "critical path: {} of {} unfinished work items",
        d.nodes.len(),
        d.remaining
    );
    for (i, n) in d.nodes.iter().enumerate() {
        println!("{:>3}. {}", i + 1, read::card(n));
    }
    if !d.cycle.is_empty() {
        eprintln!("warning: blocking cycle through {}", d.cycle.join(", "));
    }
    for h in &d.held {
        println!(
            "{}",
            output::shown(&format!("held: {} ({})", h.id, h.reason))
        );
    }
}

/// `graph changed-paths` in text mode: one path a line, each escaped as
/// every path is shown.
fn print_changed_paths(d: &mdkg_api::changes::ChangedPathsData) {
    for p in &d.paths {
        println!("{}", output::shown_path(p));
    }
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn print_commit(d: &mdkg_api::graph_write::CommitData) {
    let branch = d.branch.strip_prefix("refs/heads/").unwrap_or(&d.branch);
    match &d.commit {
        Some(commit) => println!(
            "committed {} on {branch} in {}",
            short(commit),
            output::shown_path(&d.checkout)
        ),
        None => println!("nothing to commit in {}", d.paths.join(" ")),
    }
}

fn print_checkout_sync(d: &mdkg_api::graph_write::CheckoutSyncData) {
    let main = d
        .main_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&d.main_ref);
    match d.outcome.as_str() {
        "in_step" => println!("in step: {main} = graph branch = {}", short(&d.main)),
        "graph_forwarded" => println!("graph branch fast-forwarded to {main} {}", short(&d.main)),
        "main_forwarded" => println!("{main} fast-forwarded to graph branch {}", short(&d.graph)),
        _ => println!(
            "merged {main} {} into graph branch as {}; {main} fast-forwarded to it",
            short(&d.main_before),
            short(&d.graph)
        ),
    }
}

fn print_migrate_ref(d: &mdkg_api::graph_migrate::MigrateRefData) {
    if d.already_migrated {
        println!("already on {} at {} ({} mode)", d.to, short(&d.oid), d.mode);
        return;
    }
    let verb = if d.dry_run {
        if d.replayed {
            "would resume migration"
        } else {
            "would migrate"
        }
    } else if d.replayed {
        "resumed migration"
    } else {
        "migrated"
    };
    println!(
        "{verb} {} -> {} at {} ({} mode)",
        d.from,
        d.to,
        short(&d.oid),
        d.mode
    );
    if let Some(ref pin) = d.pinned_remote_ref {
        let action = if d.dry_run { "would pin" } else { "pinned" };
        println!("  {action} mdkg.graph.remoteRef = {pin}");
    }
    for change in &d.config_changes {
        println!(
            "  config {}: {} -> {}",
            change.key,
            change.old.as_deref().unwrap_or("<unset>"),
            change.new
        );
    }
    if !d.remote_steps.is_empty() {
        println!("manual remote cutover steps (no remote was modified):");
        for step in &d.remote_steps {
            println!("  {step}");
        }
    }
}
