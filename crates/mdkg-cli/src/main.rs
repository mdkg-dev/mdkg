//! `mdkg`: the Rust kernel's command-line interface.
//!
//! Every command follows the output contract: `--json` writes one
//! envelope with coded diagnostics, and the exit code is non-zero exactly
//! when the envelope's `ok` is false.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use mdkg_api::config;
use mdkg_api::config::{RefProbe, ref_mode_probe};
use mdkg_format::{Code, Diagnostic};

/// This binary's name as invoked (argv[0]), for hints that name a command
/// to run: `mdkg`, or the name a build is installed under beside another.
use mdkg_format::program::BIN;

/// A help page's examples, named with this binary.
macro_rules! examples {
    ($($line:literal),+ $(,)?) => {
        concat!("Examples:", $("\n  ", env!("CARGO_BIN_NAME"), " ", $line),+)
    };
}

mod agents;
mod anchor;
mod auth;
mod authority;
mod backup;
mod code_main;
mod config_cmd;
mod context;
mod coord;
mod derived;
mod dispatch;
mod doctor;
mod entry;
mod events;
mod export;
mod graph;
mod graph_repair;
mod guard;
mod hook;
mod init;
mod mcp;
mod merge_driver;
mod migrate_cli;
mod msg;
mod ops_exec;
mod output;
mod pack;
mod queue;
mod read;
mod refs_foreign;
mod registry;
mod remote;
mod req;
mod review;
mod run;
mod schema;
mod scratch;
mod search;
mod serve_cli;
mod session;
mod signals;
mod skills;
mod source;
mod verify;
mod version;
mod work;
mod write;

#[derive(Debug, Parser)]
#[command(
    name = "mdkg",
    version = version::LINE,
    about = env!("CARGO_PKG_DESCRIPTION")
)]
struct Cli {
    /// Run against this repository root (default: the current directory).
    #[arg(long, short = 'r', global = true, help_heading = "Global options")]
    root: Option<PathBuf>,
    /// Act as this actor in coordination commands.
    ///
    /// The CLI defaults to $MDKG_ACTOR, then the worktree's folder name.
    /// Without `--as`, `mdkg mcp` takes $MDKG_ACTOR, then the defined agent
    /// whose saved location or committed definition is its folder, then
    /// the worktree pattern's name, else none: it has no folder-name
    /// fallback. In an ordinary checkout, pass `--as` or set $MDKG_ACTOR
    /// for MCP tools that need an actor.
    #[arg(
        long = "as",
        global = true,
        value_name = "ACTOR",
        help_heading = "Global options"
    )]
    actor: Option<String>,
    /// Let this command upgrade a managed coordinator store.
    ///
    /// The store is copied first. Any build upgrades an unmanaged store
    /// unasked; one whose machine-local config (<git common dir>/mdkg/
    /// config.local.json) sets coordination.store.managed is upgraded only
    /// by its host's activation or with this. Under a host's
    /// MDKG_REFUSE_STORE_UPGRADE, no build may, with this or without it.
    #[arg(
        long = "allow-store-upgrade",
        global = true,
        help_heading = "Global options"
    )]
    allow_store_upgrade: bool,
    /// Never write the coordinator store.
    ///
    /// The store is never created, upgraded, recovered or checkpointed.
    /// Eligible commands are `status`, `agents status`, `holds --actor`,
    /// `show`, `list`, `search`, `goal next`, `context show`, `entry standing`,
    /// `orient`, `handover --dry-run`, `store verify`, `main contains`,
    /// `main receipt`, `main wave --dry-run`,
    /// `msg inbox`, `msg pending`, `msg answered`, `msg digest`, `msg wait`,
    /// `msg thread` and `events wait`. Other commands are refused with `store.read_only`
    /// (exit 1).
    ///
    /// Status observations, graph index updates and mail read marks are
    /// skipped.
    ///
    /// A strict read of an idle WAL coordinator with neither `-wal` nor
    /// `-shm` returns no snapshot with `store.read_idle_wal`. A wait
    /// returns an empty observation. Commands that require a snapshot exit 1.
    /// In that case `show`, `list` and `search` skip the coordinator with
    /// a `store.read_only` warning and omit leases and states.
    #[arg(long = "read-only", global = true, help_heading = "Global options")]
    read_only: bool,
    /// Carry this W3C traceparent in every coordination record the
    /// command writes (default: $TRACEPARENT).
    ///
    /// Leases, changesets, status marks and sent mail note it in their
    /// log records, never in a node. An invalid value is refused here and
    /// ignored in $TRACEPARENT. A long-running `serve`, `agents up` or
    /// `msg watch` reads only the flag; `mcp` passes its trace to its tool
    /// calls, and `serve` never passes its own to a request.
    #[arg(
        long = "traceparent",
        global = true,
        value_name = "TRACEPARENT",
        help_heading = "Global options"
    )]
    traceparent: Option<String>,
    /// Judge this command by the process with this pid, not by itself.
    ///
    /// For a local service that runs commands for its clients: the pid is
    /// the proof. The live turn that process runs in is found from the
    /// repository's live-turn records by its ancestry; that turn's agent is
    /// the actor and its worktree the folder, and the turn checks walk that
    /// process's ancestry instead of this one's, by the same rules. A
    /// process in no turn is a session with none, in its own working
    /// folder (read from the process). Nothing is read from the
    /// environment. Only `status`, `holds`, `msg send`, `msg inbox`, `msg
    /// thread`, `msg ack` and `msg forward` take it, and only when this
    /// command's parent is a program `coordination.trusted_callers` in the
    /// user config names, or one directly in a folder it names
    /// (`run.caller_untrusted`); a process that has
    /// exited, or whose turn (or, in no turn, folder) can't be read, is
    /// refused (`run.caller_unreadable`).
    #[arg(
        long = "as-caller-pid",
        global = true,
        value_name = "PID",
        help_heading = "Global options"
    )]
    as_caller_pid: Option<u32>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TagsModeArg {
    Any,
    All,
}

#[derive(Debug, Args)]
struct FilterArgs {
    /// Workspace alias (`all` means every workspace).
    #[arg(long)]
    ws: Option<String>,
    /// Comma-separated node types; nodes of any of them match.
    #[arg(long = "type", value_delimiter = ',')]
    node_type: Vec<String>,
    /// Comma-separated statuses; nodes with any of them match.
    #[arg(long, value_delimiter = ',')]
    status: Vec<String>,
    /// Comma-separated tags.
    #[arg(long, value_delimiter = ',')]
    tags: Vec<String>,
    /// Whether nodes need any or all of the tags.
    #[arg(long, value_enum)]
    tags_mode: Option<TagsModeArg>,
    /// Comma-separated node fields, or `all` (default: id, type, title,
    /// status, priority, path).
    #[arg(long)]
    fields: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

/// Options for `new`.
#[derive(Debug, Args)]
struct NewArgs {
    /// Node type: task, bug, feat, spike, test, epic, goal, checkpoint, edd,
    /// dec, prd, prop or rule.
    #[arg(value_name = "TYPE")]
    node_type: String,
    #[command(flatten)]
    rest: NewRest,
}

#[derive(Debug, Args)]
struct NewRest {
    /// Title; unquoted words are joined.
    #[arg(required = true, num_args = 1..)]
    title: Vec<String>,
    /// A lasting status: backlog, todo or done (decisions: proposed and so on).
    #[arg(long)]
    status: Option<String>,
    /// Work items: 0 (highest) to 9 (lowest, the default), unless the
    /// config sets another range.
    #[arg(long)]
    priority: Option<i64>,
    /// The parent node.
    #[arg(long)]
    parent: Option<String>,
    /// The epic it belongs to.
    #[arg(long)]
    epic: Option<String>,
    /// The node before it in a chain.
    #[arg(long)]
    prev: Option<String>,
    /// The node after it in a chain.
    #[arg(long)]
    next: Option<String>,
    /// Comma-separated tags.
    #[arg(long, value_delimiter = ',')]
    tags: Vec<String>,
    /// Comma-separated owners.
    #[arg(long, value_delimiter = ',')]
    owners: Vec<String>,
    /// Comma-separated nodes it refers to.
    #[arg(long, value_delimiter = ',')]
    refs: Vec<String>,
    /// Comma-separated nodes it relates to.
    #[arg(long, value_delimiter = ',')]
    relates: Vec<String>,
    /// Comma-separated nodes that block it.
    #[arg(long = "blocked-by", value_delimiter = ',')]
    blocked_by: Vec<String>,
    /// Comma-separated nodes it blocks.
    #[arg(long, value_delimiter = ',')]
    blocks: Vec<String>,
    /// Comma-separated skill slugs.
    #[arg(long, value_delimiter = ',')]
    skills: Vec<String>,
    /// Checkpoints: the nodes covered.
    #[arg(long, value_delimiter = ',')]
    scope: Vec<String>,
    /// Checkpoints: implementation, test-proof, goal-closeout, audit or handoff.
    #[arg(long)]
    kind: Option<String>,
    /// Your id for this create: a retry with the same id and the same
    /// request returns the node the first call made, and makes no other.
    #[arg(long, value_name = "ID")]
    request_id: Option<String>,
    /// The node's Markdown body, replacing its template's, from this file
    /// (`-` for stdin); the front matter is still the template's.
    #[arg(long = "body-file", value_name = "PATH")]
    body_file: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum GoalCommand {
    /// Show the active goal and any leases inside it.
    #[command(after_help = examples!("goal current"))]
    Current {
        /// Read this checkout's own graph folder, not the graph the
        /// coordinator's authority reads (checkout mode only).
        #[arg(long)]
        from_worktree: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the next work item in a goal (default: the active goal).
    #[command(after_help = examples!("goal next", "goal next <goal-id> --json"))]
    Next {
        /// The goal's id.
        goal: Option<String>,
        /// Read this checkout's own graph folder, not the graph the
        /// coordinator's authority reads (checkout mode only).
        #[arg(long)]
        from_worktree: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Make a goal the active one, pausing any other.
    #[command(after_help = examples!("goal activate <goal-id>"))]
    Activate {
        /// The goal's id.
        goal: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Pause a goal.
    #[command(after_help = examples!("goal pause <goal-id>"))]
    Pause {
        /// The goal's id.
        goal: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Mark a goal achieved.
    #[command(after_help = examples!("goal done <goal-id>"))]
    Done {
        /// The goal's id.
        goal: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List nodes.
    #[command(after_help = examples!("list --type task --status todo", "list --blocked --json"))]
    List {
        #[command(flatten)]
        filters: FilterArgs,
        /// Only nodes in this epic (an id, id prefix or title fragment).
        #[arg(long)]
        epic: Option<String>,
        /// Only nodes with this priority.
        #[arg(long)]
        priority: Option<i64>,
        /// Only blocked nodes.
        #[arg(long)]
        blocked: bool,
    },
    /// Show one node.
    #[command(after_help = examples!("show <id>", "show <id> --meta --json"))]
    Show {
        /// The node: a full id, a unique id prefix or a title fragment.
        id: String,
        /// Workspace hint.
        #[arg(long)]
        ws: Option<String>,
        /// Omit the body.
        #[arg(long)]
        meta: bool,
        /// Comma-separated node fields, or `all` (the default).
        #[arg(long)]
        fields: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Search ids, titles, fields and bodies, best match first.
    #[command(after_help = examples!("search lease renew", "search lease renew --limit 10 --json"))]
    Search(Box<search::SearchArgs>),
    /// Rebuild the derived index, or show its state.
    #[command(subcommand, after_help = examples!("index status", "index rebuild"))]
    Index(derived::IndexCommand),
    /// Query the graph: refs, backrefs, the ready set, a goal's critical path.
    #[command(
        subcommand,
        after_help = examples!("graph ready --limit 5", "graph backrefs <id>", "graph critical-path <goal-id>")
    )]
    Graph(graph::GraphCommand),
    /// Locate local scratch shared by the repository's worktrees.
    #[command(subcommand, after_help = examples!("scratch path", "scratch path --shared"))]
    Scratch(scratch::ScratchCommand),
    /// Ask whether code main has commits or tasks, from its observation,
    /// and record the waves main took.
    #[command(
        subcommand,
        after_help = examples!(
            "main observe",
            "main contains --commit <full-sha>",
            "main wave <wave> --base <full-sha> --head <full-sha>"
        )
    )]
    Main(code_main::MainCommand),
    /// The graph's agent sessions and their turns.
    #[command(
        subcommand,
        after_help = examples!("session list --live", "session show <session-id>")
    )]
    Session(session::SessionCommand),
    /// The graph's work queue: items the agent service's rules act on.
    #[command(
        subcommand,
        after_help = examples!("queue summary", "queue list --pending")
    )]
    Queue(queue::QueueCommand),
    /// The graph's event log: wait for the first event for an agent,
    /// mailbox or channel after a cursor.
    #[command(
        subcommand,
        after_help = examples!("events wait --agent <agent> --after <cursor>")
    )]
    Events(events::EventsCommand),
    /// Change where work definitions live.
    #[command(subcommand)]
    Work(work::WorkCommand),
    /// Edit and save node bodies in checkout and graph-ref mode.
    #[command(subcommand, after_help = examples!("node edit <id>", "node save <id>"))]
    Node(coord::node_edit::NodeCommand),
    /// Inspect configuration layers and their sources.
    #[command(subcommand)]
    Config(config_cmd::ConfigCommand),
    /// Show, pin and unpin the session context: the rulings and working
    /// practices in force.
    #[command(subcommand, after_help = examples!("context show", "context pin <id> --by human:alice --permanent"))]
    Context(context::ContextCommand),
    /// Build a markdown context pack around a node or a query, in a token
    /// budget.
    #[command(after_help = examples!("pack <id>"))]
    Pack(Box<pack::PackArgs>),
    /// Publish checkpoints and mail the next orchestrator a dated start pack.
    Handover(Box<pack::HandoverArgs>),
    /// Read the handover pack, or render current context and work.
    ///
    /// The recipient's saved pack needs no coordinator read. With --live, with
    /// --goal, or before the first handover, orient reads current data. The
    /// schema, records, and graph and pack caches stay unchanged. By default,
    /// SQLite may create an empty -wal file and a -shm index on an idle WAL store.
    ///
    /// --read-only creates no files. If a required side file is missing, live
    /// coordination sources show as unavailable (store.read_idle_wal).
    /// A live connection holding both files open permits the full read.
    Orient(pack::OrientArgs),
    /// List the graph's refs into other graphs and, given a map of graph
    /// ids to repositories, check that each names a node there.
    #[command(after_help = examples!("refs --foreign", "refs --foreign --map graphs.json --json"))]
    Refs(refs_foreign::RefsArgs),
    /// Validate the graph.
    #[command(after_help = examples!("validate", "validate --changed-only --json"))]
    Validate {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Don't print warnings.
        #[arg(long)]
        quiet: bool,
        /// Print every warning (default: one summary line per warning code
        /// that occurs more than once).
        #[arg(long, conflicts_with = "quiet")]
        warnings: bool,
        /// Report only on files changed since the branch left main.
        #[arg(long)]
        changed_only: bool,
        /// Report historical task files matching the approved baseline as warnings.
        #[arg(long)]
        legacy: bool,
        /// Print the shrink-only EARS baseline for this full starting commit ID.
        #[arg(long, value_name = "COMMIT", conflicts_with_all = ["legacy", "changed_only"])]
        emit_baseline: Option<String>,
    },
    /// Create a node.
    ///
    /// In a 0.7 graph its id is minted (`<type>-<uuidv7>`); in a 0.6.0 graph
    /// the shared coordinator numbers it.
    #[command(after_help = examples!(
        "new task Fix the login timeout",
        "new task \"Add retries\" --parent <goal-id> --priority 2 --json",
        "new task \"Add retries\" --status todo --body-file task.md"
    ))]
    New(NewArgs),
    /// Finish a work item: record its version and write `status: done`.
    #[command(after_help = examples!("done <id>", "done <id> --checkpoint"))]
    Done {
        /// Node id.
        target: String,
        /// Also create a checkpoint node covering it.
        #[arg(long)]
        checkpoint: bool,
        /// Accept every gate failure a residual may record, for this
        /// reason, before finishing: a person's (outside turns), or a
        /// coordinator's on a node no live lease holds.
        #[arg(long, value_name = "REASON")]
        residual: Option<String>,
        /// Record why the work item is done in its ledger.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
        /// Judge the gate at this commit, the task's merged head, instead
        /// of HEAD: later commits of other tasks on the same files don't
        /// count against it. HEAD must already hold it.
        #[arg(long, value_name = "SHA")]
        at: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create and edit nodes from a batch (JSON), checked whole before
    /// anything is written, and recorded as one commit.
    #[command(after_help = examples!("batch --data-file plan.json --dry", "batch --data-file - --json < plan.json"))]
    Batch {
        /// The batch, a JSON file (`-` for stdin): `{"nodes": [...],
        /// "edits": [...], "known": {...}, "message": "..."}`.
        #[arg(long = "data-file", value_name = "FILE")]
        data_file: std::path::PathBuf,
        /// Check it and print the plan; write nothing.
        #[arg(long)]
        dry: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set a temporary status (review or blocked), or clear it.
    #[command(after_help = examples!("update <id> --status review", "update <id> --clear"))]
    Update {
        /// Node id; with --clear, also the path `status` lists for a state
        /// whose node isn't in this worktree (yours only).
        target: String,
        /// review or blocked.
        #[arg(long)]
        status: Option<String>,
        /// Clear the temporary status.
        #[arg(long, conflicts_with = "status")]
        clear: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the next work item to pick up (the full record).
    #[command(after_help = examples!("next", "next --json"))]
    Next {
        /// Follow this node's `next` edge instead.
        id: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show and change goals: current, next, activate, pause, done.
    #[command(subcommand, after_help = examples!("goal current", "goal activate <goal-id>"))]
    Goal(GoalCommand),
    /// Report files whose frontmatter isn't canonical; `--write` fixes them.
    #[command(after_help = examples!("format", "format --write"))]
    Format {
        /// Node ids (default: every node).
        ids: Vec<String>,
        /// Rewrite the files (skips files leased by others).
        #[arg(long)]
        write: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change a node's type: its id and every ref to it (format 0.7).
    #[command(after_help = examples!("retype <id> bug"))]
    Retype {
        /// The node: an id, legacy id or handle.
        target: String,
        /// The new type.
        new_type: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Claim a node, file, folder, role or turn.
    ///
    /// A role is `role:<name>` (its mailbox), a turn `run:<name>`. Claiming
    /// again renews your lease, except a turn, which `renew` extends.
    #[command(after_help = examples!("claim <id>", "claim src/a.rs src/b.rs", "claim --new src/new_module.rs", "claim role:reviewer"))]
    Claim {
        /// Node id, file or folder path, `role:<name>` or `run:<name>`
        /// (names: lowercase a-z, 0-9, `.`, `_`, `-` and `:`, up to 120).
        /// More targets may follow: all are claimed or none, one lease
        /// each, and the options apply to every one. Beside a lease
        /// authority, several targets in one call are refused (claim each
        /// on its own); one target then is still fine.
        target: String,
        /// The targets after the first. Hidden, so the served HTTP
        /// operation (derived from these arguments) still takes one
        /// target, and its refusal of turns and roles still sees it.
        #[arg(hide = true, num_args = 0..)]
        more: Vec<String>,
        /// A path you're about to create: lease it as a path, without the
        /// missing-file warning.
        ///
        /// A path no worktree has yet is leased as a folder would be; your
        /// lease keeps that mode until you release it.
        #[arg(long)]
        new: bool,
        /// Keep a path the config shares to yourself for this claim.
        #[arg(long)]
        exclusive: bool,
        /// For a lease authority's host: the target is a canonical scope
        /// (relative to the repository's top), at least this strict.
        #[arg(long, hide = true, value_parser = ["exclusive", "shared"], conflicts_with = "new")]
        mode: Option<String>,
        /// With --mode: the scope is this node's (always exclusive).
        #[arg(long, hide = true, requires = "mode")]
        node: Option<String>,
        /// With --mode: the worker's branch, for a repository that scopes
        /// path leases by branch.
        #[arg(long, hide = true, requires = "mode", conflicts_with = "node")]
        branch: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check whether you hold a lease covering a scope.
    ///
    /// The scope is relative to the repository root. Read-only, as a lease
    /// authority asks it.
    #[command(after_help = examples!("holds src/lib.rs"))]
    Holds {
        /// The scope.
        scope: String,
        /// The node the scope is (its qualified id): held only if nobody
        /// holds the node under another path.
        #[arg(long)]
        node: Option<String>,
        /// For a lease authority's client: the branch its checkout is on,
        /// in a repository that scopes path leases by branch.
        #[arg(long, hide = true)]
        branch: Option<String>,
        /// For a lease authority's client: its checkout is detached.
        #[arg(long, hide = true, conflicts_with = "branch")]
        detached: bool,
        /// Ask whether this actor holds a named scope (a `run:`, a
        /// `role:` or a node), from the store as it is: no observation,
        /// no expiry, no lease taken and nothing written.
        // Not `actor`: that's the global `--as`'s id, which clap would fill
        // this from.
        #[arg(long = "actor", id = "holder", conflicts_with_all = ["node", "branch", "detached"])]
        holder: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Ask about leases others hold: request.
    #[command(subcommand)]
    Lease(coord::LeaseCommand),
    /// Renew every active lease you hold.
    ///
    /// Run in a session (`MDKG_SESSION`), it leaves alone the leases
    /// another session of yours holds: such a lease has no term, and only
    /// its own session renews or releases it.
    #[command(after_help = examples!("renew"))]
    Renew {
        /// Internal receiver heartbeat: only this local turn, no authority.
        #[arg(long, hide = true)]
        local_turn: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Give up your lease without finishing; a lease that already ended is
    /// fine.
    ///
    /// `--all` releases every active lease you hold: run it once your head
    /// has merged and you've committed everything. Each lease is released
    /// on its own, so running it again finishes a run that stopped part
    /// way. `--clean` releases only the path leases with nothing
    /// uncommitted in their paths (ignored files, hidden index entries and
    /// submodules count as open work) that weren't just claimed. The
    /// launcher runs it as each agent after every turn. `--committed`
    /// releases, right away, the path leases you've committed to since
    /// claiming them and left with nothing uncommitted, and lists the ones
    /// it kept and why: run it after a commit to let others in.
    ///
    /// A lease a session holds (one claimed with `MDKG_SESSION` set) is
    /// released, renewed or claimed again only in that session: another
    /// session of the same actor is refused with `coord.held_by_session`,
    /// and `--all`, `--clean` and `--committed` keep that lease, with a
    /// warning. A command run in no session keeps the actor's rule: so a
    /// person or a coordinator acting as the actor still releases it.
    #[command(after_help = examples!(
        "release <id>",
        "release src/lib.rs",
        "release --all",
        "release --clean",
        "release --committed"
    ))]
    Release {
        /// Node id, file or folder path, `role:<name>`, `run:<name>`, or
        /// lease id. More targets may follow: all are released or none, in
        /// one transaction. Beside a lease authority, several targets in
        /// one call are refused (release each on its own).
        #[arg(required_unless_present_any = ["scope", "all", "clean", "committed"])]
        target: Option<String>,
        /// The targets after the first. Hidden, so the served HTTP
        /// operation (derived from these arguments) still takes one target.
        #[arg(hide = true, num_args = 0.., requires = "target")]
        more: Vec<String>,
        /// For a lease authority's host: release your lease on this
        /// canonical scope (relative to the repository's top) instead.
        #[arg(long, hide = true, conflicts_with = "target")]
        scope: Option<String>,
        /// With --scope: the branch the client's checkout is on, in a
        /// repository that scopes path leases by branch.
        #[arg(long, hide = true, requires = "scope")]
        branch: Option<String>,
        /// With --scope: the client's checkout is detached.
        #[arg(long, hide = true, requires = "scope", conflicts_with = "branch")]
        detached: bool,
        /// Release every active lease you hold.
        #[arg(long, conflicts_with_all = ["target", "scope", "clean", "committed"])]
        all: bool,
        /// Release your path leases whose paths have no uncommitted or
        /// staged changes in this worktree and that you didn't claim in the
        /// last 30 minutes: the leases `renew` lets lapse. Never a node,
        /// role or turn lease.
        #[arg(long, conflicts_with_all = ["target", "scope", "committed"])]
        clean: bool,
        /// Release your path leases whose paths have no uncommitted,
        /// staged or ignored changes in this worktree and that a commit of
        /// yours here touched since you claimed them, with no 30-minute
        /// wait. Lists each path lease it kept, and why. Only in your own
        /// worktree, and only this repository's leases (not a lease
        /// authority's).
        #[arg(long, conflicts_with_all = ["target", "scope"])]
        committed: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show leases, the settlement queue and your unacked mail.
    ///
    /// Every active lease, yours first; --mine lists only yours. Expired
    /// leases are yours, everyone's with --all. JSON always lists everyone's
    /// active leases, marking yours.
    #[command(after_help = examples!("status", "status --mine", "status --all"))]
    Status {
        /// List everyone's expired leases too, not only yours.
        #[arg(long)]
        all: bool,
        /// List only your own active leases (text; JSON lists everyone's).
        #[arg(long)]
        mine: bool,
        /// Don't record what main holds: write nothing to the store (a
        /// live view's poll). Settlement shown is still current.
        #[arg(long)]
        no_observe: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stack this worktree on unmerged versions it lacks.
    #[command(after_help = examples!("sync", "sync <id>"))]
    Sync {
        /// Node id or folder path (default: the whole graph).
        target: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Drop a changeset whose branch won't merge, and work built on it.
    #[command(after_help = examples!("abandon cs-3", "abandon --branch my-branch"))]
    Abandon {
        /// Changeset id (`cs-<n>`).
        #[arg(required_unless_present = "branch")]
        changeset: Option<String>,
        /// Abandon every open changeset from this branch instead, and close
        /// the review rounds whose heads only it holds.
        #[arg(long, conflicts_with = "changeset")]
        branch: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Serve the graph and leases to coding agents over stdio MCP.
    #[command(after_help = examples!("mcp --as <agent>"))]
    Mcp,
    /// The ledger: entries on a node (findings, questions, decisions, issues, reviews, requirements) and its gate.
    #[command(subcommand, after_help = examples!("entry list <node>", "entry fix <node> F2 --sha <sha>", "entry gate <node>"))]
    Entry(entry::EntryCommand),
    /// The requirements in a node's body, with their ledger states.
    #[command(subcommand, after_help = examples!("req list <node> --json"))]
    Req(req::ReqCommand),
    /// Review rounds: how many a node has, as the round cap counts them.
    #[command(subcommand, after_help = examples!("review rounds <node> --json"))]
    Review(review::ReviewCommand),
    /// Send and read messages: send, inbox, wait, ack, thread, import.
    #[command(subcommand, after_help = examples!("msg inbox", "msg send --channel dev --kind note --text \"Tests pass on main\""))]
    Msg(msg::MsgCommand),
    /// Manage channels: create, join, leave, list.
    #[command(subcommand, after_help = examples!("channel list", "channel join dev"))]
    Channel(msg::RoomCommand),
    /// Deprecated alias for channel.
    #[command(subcommand, hide = true)]
    Room(msg::RoomCommand),
    /// Manage definitions and run agents: add, edit, rm, up, status, resume.
    #[command(subcommand, after_help = examples!("agents status", "agents up --once"))]
    Agents(agents::AgentsCommand),
    /// The API key fallback's helper: `auth key <provider>`.
    #[command(subcommand, after_help = examples!("auth key anthropic"))]
    Auth(auth::AuthCommand),
    /// What an agent harness's hooks run: one router (`hooks run`) for the
    /// mail notice, the stop reminders, the idle wake and the lease guards.
    ///
    /// Reads the harness's hook input on stdin and prints its output. Says
    /// nothing outside a graph; never shows a message's body. `hook` is an
    /// alias, and `start|stop|wait|edit` are 0.7.0's commands, kept for one
    /// release.
    #[command(
        name = "hooks",
        alias = mdkg_ops::registry::HOOKS_ALIAS,
        after_help = examples!(
            "hooks run --harness claude --native PreToolUse",
            "hooks run --harness opencode --native context",
            "hook start --harness claude"
        )
    )]
    Hook(hook::HookArgs),
    #[command(name = "__receiver-queue-guard", hide = true)]
    ReceiverQueueGuard { spec: String, owner: u32 },
    /// What git runs to merge a node file (registered by install and init).
    #[command(name = "merge-driver", hide = true)]
    MergeDriver(merge_driver::MergeDriverArgs),
    /// Set up Claude Code, Codex and OpenCode for this project.
    ///
    /// Writes exactly the projections .mdkg/config.json lists: MCP configs,
    /// the AGENTS.md block, skill mirrors and, with --hooks, hooks.
    /// --enable and --disable change the list, then sync. --setup moves
    /// the clone to the graph ref (personal, professional or local);
    /// --checkout-mode moves it back.
    #[command(after_help = examples!(
        "install --enable agents-md,mcp:claude,skills:.claude/skills --dry-run",
        "install",
        "install --disable mcp:opencode",
        "install --setup local --dry-run",
        "install --setup professional --graph-remote mine",
        "install --hooks"
    ))]
    Install(run::InstallArgs),
    /// List or restore copies of the coordinator store.
    #[command(subcommand, after_help = examples!("store snapshots"))]
    Store(backup::StoreCommand),
    /// Write the record chain's head hash to an anchor file.
    ///
    /// The file is .mdkg/anchors/<store-id>.json, for you to commit.
    #[command(after_help = examples!("anchor"))]
    Anchor {
        /// Replace an anchor the chain no longer holds (after a restore).
        #[arg(long)]
        force: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Export work state as a bundle anyone can verify.
    ///
    /// `--work` writes the coordinator's record chain.
    #[command(after_help = examples!("export --work", "export --work --out work.jsonl"))]
    Export {
        /// The coordinator's record chain.
        #[arg(long)]
        work: bool,
        /// Where to write it (default: mdkg-work-<store>-<seq>.jsonl here).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replace the file if it exists.
        #[arg(long)]
        force: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Verify a work bundle, or this repository's store, against an anchor.
    ///
    /// Verifying a bundle needs no repository.
    #[command(after_help = examples!("verify work.jsonl", "verify"))]
    Verify {
        /// The bundle; without one, the repository's store.
        bundle: Option<PathBuf>,
        /// The anchor to check against (default for the store: the
        /// graph's own).
        #[arg(long)]
        anchor: Option<PathBuf>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check the repository's architecture rules against its baselines.
    ///
    /// guard.toml at the repository root names the checks and the folder
    /// of their baselines: spawn-allowlist, one-spawner, timer-allowlist,
    /// cli-op-modules, not-moved, process-table, git-spawn-budgets, layers,
    /// file-size, script-files, clippy-lints, negative-kill, test-hygiene, interim,
    /// clippy-expect and deny-exceptions. Exit codes: 0 no violations; 2 a violation
    /// (guard.violation); 3 no guard.toml (guard.config_missing); 1 invalid
    /// configuration or input; 4 the sources can't be read.
    #[command(after_help = examples!("guard", "guard --base main", "guard --measured spawns.json --json"))]
    Guard(guard::GuardArgs),
    /// Bring a 0.6 graph onto format 0.7.
    ///
    /// Plan with --dry-run, then --apply <hash>; --status shows how far it
    /// got, and --rollback reverts it.
    #[command(after_help = examples!("migrate --dry-run", "migrate --apply <hash>", "migrate --status"))]
    Migrate(migrate_cli::MigrateArgs),
    /// Show which build this is: version, commit, dirty tree, build date.
    #[command(after_help = examples!("version --json"))]
    Version {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start a graph here: config, setup README and the mdkg-workflow skill.
    ///
    /// Also registers the `mdkg-node` merge driver in the local Git config
    /// when run in a Git repository. Enable integrations with `install
    /// --enable`. See .mdkg/README.md for setup.
    #[command(after_help = examples!("init", "init --dry-run"))]
    Init(init::InitArgs),
    /// Check this setup: build, PATH, git, config, graph, store, mirrors,
    /// MCP, agents, hooks.
    ///
    /// Changes nothing, except --repair adds missing clone-local graph identity records.
    #[command(after_help = examples!("doctor", "doctor --json"))]
    Doctor(doctor::DoctorArgs),
    /// List, show, validate, add and sync skills in .mdkg/skills.
    #[command(subcommand, alias = mdkg_ops::registry::SKILLS_ALIAS, after_help = examples!("skills list", "skills show <slug>"))]
    Skills(skills::SkillsCommand),
    /// Pin sources and check the nodes that point at them.
    #[command(subcommand, after_help = examples!("source status", "source diff <node>"))]
    Source(source::SourceCommand),
    /// Print the JSON Schema of a command's output.
    ///
    /// Run mdkg schema without a name to list schema IDs such as mdkg.msg.send.v1.
    /// To print one schema, supply the command name, joining subcommands with
    /// dots (msg.send for msg send).
    ///
    /// The listed room.* schemas belong to the deprecated room alias. Use channel and its channel.* schemas instead.
    #[command(after_help = examples!("schema msg.send", "schema agents.status"))]
    Schema {
        /// Command name in dotted form for subcommands (default: list schema IDs).
        command: Option<String>,
        /// Write every schema into this folder instead.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    // serve: `serve`, `machine`, `remote`, `git-serve`, `git-hook`. Their
    // commands are added in serve_cli, never here.
    #[command(flatten)]
    Serve(serve_cli::ServeCommand),
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Command::List { .. } => "list",
            Command::Show { .. } => "show",
            Command::Search(_) => "search",
            Command::Index(c) => c.name(),
            Command::Graph(c) => c.name(),
            Command::Scratch(c) => c.name(),
            Command::Main(c) => c.name(),
            Command::Session(c) => c.name(),
            Command::Queue(c) => c.name(),
            Command::Events(c) => c.name(),
            Command::Node(c) => c.name(),
            Command::Work(c) => c.name(),
            Command::Config(c) => c.name(),
            Command::Context(c) => c.name(),
            Command::Handover(_) => "handover",
            Command::Orient(_) => "orient",
            Command::Pack(_) => "pack",
            Command::Validate { .. } => "validate",
            Command::Refs(_) => "refs",
            Command::Claim { .. } => "claim",
            Command::Release { .. } => "release",
            Command::Holds { .. } => "holds",
            Command::Renew { .. } => "renew",
            Command::Lease(l) => l.name(),
            Command::Status { .. } => "status",
            Command::Sync { .. } => "sync",
            Command::Abandon { .. } => "abandon",
            Command::Version { .. } => "version",
            Command::Schema { .. } => "schema",
            Command::Mcp => "mcp",
            Command::New(_) => "new",
            Command::Done { .. } => "done",
            Command::Batch { .. } => "batch",
            Command::Update { .. } => "update",
            Command::Next { .. } => "next",
            Command::Goal(g) => match g {
                GoalCommand::Current { .. } => "goal.current",
                GoalCommand::Next { .. } => "goal.next",
                GoalCommand::Activate { .. } => "goal.activate",
                GoalCommand::Pause { .. } => "goal.pause",
                GoalCommand::Done { .. } => "goal.done",
            },
            Command::Format { .. } => "format",
            Command::Retype { .. } => "retype",
            Command::Entry(e) => e.name(),
            Command::Req(r) => r.name(),
            Command::Review(r) => r.name(),
            Command::Msg(m) => m.name(),
            Command::Channel(r) => r.channel_name(),
            Command::Room(r) => r.name(),
            Command::Agents(a) => a.name(),
            Command::Auth(a) => a.name(),
            Command::Hook(_) => "hooks",
            Command::ReceiverQueueGuard { .. } => "cli",
            Command::MergeDriver(_) => "merge-driver",
            Command::Install { .. } => "install",
            Command::Store(s) => s.name(),
            Command::Anchor { .. } => "anchor",
            Command::Export { .. } => "export",
            Command::Verify { .. } => "verify",
            Command::Guard(_) => "guard",
            Command::Init(_) => "init",
            Command::Doctor(_) => "doctor",
            Command::Skills(s) => s.name(),
            Command::Source(s) => s.name(),
            Command::Migrate(_) => "migrate",
            Command::Serve(c) => c.name(),
        }
    }

    fn json(&self) -> bool {
        match self {
            Command::List { filters, .. } => filters.json,
            Command::Search(a) => a.filters.json,
            Command::Index(c) => c.json(),
            Command::Graph(c) => c.json(),
            Command::Scratch(c) => c.json(),
            Command::Main(c) => c.json(),
            Command::Session(c) => c.json(),
            Command::Queue(c) => c.json(),
            Command::Events(c) => c.json(),
            Command::Node(c) => c.json(),
            Command::Work(c) => c.json(),
            Command::Config(c) => c.json(),
            Command::Context(c) => c.json(),
            Command::Handover(a) => a.json,
            Command::Orient(a) => a.json,
            Command::Pack(a) => a.json,
            Command::Refs(a) => a.json,
            Command::Show { json, .. }
            | Command::Validate { json, .. }
            | Command::Claim { json, .. }
            | Command::Release { json, .. }
            | Command::Holds { json, .. }
            | Command::Renew { json, .. }
            | Command::Status { json, .. }
            | Command::Sync { json, .. }
            | Command::Abandon { json, .. }
            | Command::Done { json, .. }
            | Command::Batch { json, .. }
            | Command::Update { json, .. }
            | Command::Next { json, .. }
            | Command::Format { json, .. }
            | Command::Retype { json, .. } => *json,
            Command::New(a) => a.rest.json,
            Command::Goal(g) => match g {
                GoalCommand::Current { json, .. }
                | GoalCommand::Next { json, .. }
                | GoalCommand::Activate { json, .. }
                | GoalCommand::Pause { json, .. }
                | GoalCommand::Done { json, .. } => *json,
            },
            Command::Entry(e) => e.json(),
            Command::Req(r) => r.json(),
            Command::Review(r) => r.json(),
            Command::Msg(m) => m.json(),
            Command::Lease(l) => l.json(),
            Command::Channel(r) | Command::Room(r) => r.json(),
            Command::Agents(a) => a.json(),
            Command::Auth(_) => false,
            Command::Hook(_) => false,
            Command::ReceiverQueueGuard { .. } | Command::MergeDriver(_) => false,
            Command::Install(a) => a.json,
            Command::Store(s) => s.json(),
            Command::Anchor { json, .. }
            | Command::Export { json, .. }
            | Command::Verify { json, .. }
            | Command::Guard(guard::GuardArgs { json, .. }) => *json,
            Command::Init(a) => a.json,
            Command::Doctor(a) => a.json,
            Command::Skills(s) => s.json(),
            Command::Source(s) => s.json(),
            Command::Migrate(a) => a.json,
            Command::Version { json } => *json,
            Command::Schema { .. } => true,
            Command::Mcp => false,
            Command::Serve(c) => c.json(),
        }
    }
}

/// The caller this command's turn checks judge: this process, or under
/// `--as-caller-pid` the process a trusted service runs it for, with the
/// mark, agent and worktree of the turn that process runs in.
static CALLER: std::sync::OnceLock<mdkg_api::Caller> = std::sync::OnceLock::new();

pub(crate) fn caller() -> &'static mdkg_api::Caller {
    CALLER.get_or_init(mdkg_api::Caller::this_process)
}

/// Whether `command` is one a trusted service runs as its caller (the
/// eight a local service's clients reach): `status`, `agents status`,
/// `holds`, and `msg send`, `inbox`, `thread`, `ack` and `forward`.
fn caller_command(command: &Command) -> bool {
    matches!(
        command,
        Command::Status { .. }
            | Command::Agents(agents::AgentsCommand::Status { .. })
            | Command::Holds { .. }
            | Command::Msg(
                msg::MsgCommand::Send(_)
                    | msg::MsgCommand::Inbox(_)
                    | msg::MsgCommand::Thread(_)
                    | msg::MsgCommand::Ack(_)
                    | msg::MsgCommand::Forward(_)
            )
    )
}

/// `--as-caller-pid`: only the caller commands take it, and only from a
/// trusted caller; then the turn that process runs in, found by its
/// ancestry in the live-turn records of the repository at `root` (the
/// caller's own working folder by default), gives the actor and folder,
/// and every turn check walks that process's ancestry. In no turn, the
/// caller's working folder is the folder.
fn adopt_caller(
    command: &Command,
    pid: u32,
    root: Option<&Path>,
) -> Result<(), mdkg_api::GraphError> {
    if !caller_command(command) {
        return Err(mdkg_api::GraphError::usage(
            Code::UsageInvalidArguments,
            "only status, holds, msg send, msg inbox, msg thread, msg ack and msg forward \
             take --as-caller-pid; nothing ran",
        )
        .with_hint("run it without --as-caller-pid"));
    }
    let trusted = mdkg_session::caller::user_trusted_callers().map_err(|why| {
        mdkg_api::GraphError::usage(
            Code::ConfigInvalid,
            format!("--as-caller-pid was refused: {why}"),
        )
    })?;
    let expected_start = mdkg_api::host::started(pid);
    mdkg_session::caller::vouch(pid, &trusted).map_err(run::graph_error)?;
    let expected_start = expected_start.ok().flatten().ok_or_else(|| {
        mdkg_api::GraphError::failure(
            Code::RunCallerUnreadable,
            "--as-caller-pid was refused: the caller's process start time can't be read; nothing ran",
        )
        .with_hint("the caller must still run, as this user")
    })?;
    let caller = mdkg_api::caller::of_pid(pid, &expected_start, root)?;
    CALLER.set(caller).map_err(|_| {
        mdkg_api::GraphError::usage(
            Code::UsageInvalidArguments,
            "--as-caller-pid was already applied; nothing ran",
        )
    })
}

fn early_failure(command: &str, json: bool, d: Diagnostic, exit: u8) -> ExitCode {
    // `agents up --json` prints one envelope per line, its failures too.
    if command == "agents.up" && json {
        agents::print_line_failure(d);
        return ExitCode::from(exit);
    }
    let report: output::Report<()> = output::Report {
        data: None,
        diagnostics: vec![d],
        failure: Some(mdkg_api::ErrorKind::Usage),
    };
    output::emit(command, json, report, |_| {});
    ExitCode::from(exit)
}

/// `gate` is the committed authority the ref-mode config gate read.
fn run(cli: Cli, root: &Path, gate: Option<mdkg_api::graph_ref::Authority>) -> u8 {
    let actor = cli.actor;
    match cli.command {
        Command::List { .. } | Command::Show { .. } | Command::Search(_) => {
            unreachable!("list, show and search run through the registry's dispatcher")
        }
        Command::Index(_) => unreachable!("index runs through the registry's dispatcher"),
        Command::Graph(_) => unreachable!("graph runs through the registry's dispatcher"),
        Command::Handover(_) | Command::Orient(_) => {
            unreachable!("handover and orient run through the registry")
        }
        Command::Pack(_) => unreachable!("pack runs through the registry's dispatcher"),
        Command::Refs(a) => refs_foreign::run(root, &a),
        Command::Validate { .. } => unreachable!("validate runs through the registry's dispatcher"),
        Command::New(_) => unreachable!("new runs through the registry's dispatcher"),
        Command::Done { .. } => unreachable!("done runs through the registry's dispatcher"),
        Command::Batch { .. } => unreachable!("batch runs through the registry's dispatcher"),
        Command::Next { .. } => unreachable!("next runs through the registry's dispatcher"),
        Command::Goal(_) => unreachable!("goal runs through the registry's dispatcher"),
        Command::Format { .. } => unreachable!("format runs through the registry's dispatcher"),
        Command::Retype { .. } => unreachable!("retype runs through the registry's dispatcher"),
        Command::Status { .. }
        | Command::Lease(_)
        | Command::Update { .. }
        | Command::Claim { .. }
        | Command::Holds { .. }
        | Command::Renew { .. }
        | Command::Release { .. }
        | Command::Sync { .. }
        | Command::Abandon { .. } => {
            unreachable!("moved coordination operations run through the registry's dispatcher")
        }
        Command::Mcp => mcp::serve(
            root,
            mdkg_ops::caller::named(actor.as_deref(), caller().actor.as_deref()),
            gate,
        ),
        Command::Entry(_) => unreachable!("entry runs through the registry's dispatcher"),
        Command::Req(_) => unreachable!("req list runs through the registry's dispatcher"),
        Command::Review(_) => unreachable!("review runs through the registry's dispatcher"),
        Command::Msg(m) => msg::moved_elsewhere(m.name(), m.json()),
        Command::Channel(_) | Command::Room(_) => unreachable!("channel runs in the dispatcher"),
        Command::Agents(a) => agents::run(root, actor, &a),
        Command::Scratch(s) => scratch::moved_elsewhere(&s),
        Command::Main(m) => code_main::moved_elsewhere(&m),
        Command::Session(s) => session::moved_elsewhere(&s),
        Command::Queue(q) => queue::moved_elsewhere(&q),
        Command::Events(e) => events::moved_elsewhere(&e),
        Command::Node(_) => {
            unreachable!("node edit and save run through the registry's dispatcher")
        }
        Command::Work(_) => unreachable!("work localize runs as a registry operation"),
        Command::Config(_) => unreachable!("config inspection runs without the coordinator"),
        Command::Context(_) => unreachable!("context runs through the registry's dispatcher"),
        Command::Auth(_) => unreachable!("auth runs without a graph"),
        Command::Hook(_) => unreachable!("hooks find their own graph"),
        Command::ReceiverQueueGuard { .. } => unreachable!("guard runs before graph discovery"),
        Command::MergeDriver(_) => unreachable!("git's merge driver runs before graph discovery"),
        Command::Install(_) => unreachable!("install runs through the registry's dispatcher"),
        Command::Store(_) => unreachable!("store runs through the registry's dispatcher"),
        Command::Anchor { .. } => unreachable!("anchor runs through the registry's dispatcher"),
        Command::Export { .. } => unreachable!("export runs through the registry's dispatcher"),
        Command::Verify { .. } => unreachable!("verify runs through the registry's dispatcher"),
        Command::Guard(_) => unreachable!("guard runs through the registry's dispatcher"),
        Command::Skills(_) => unreachable!("skills runs through the registry's dispatcher"),
        Command::Source(_) => unreachable!("source runs through the registry's dispatcher"),
        Command::Init(_) | Command::Doctor(_) => {
            unreachable!("init and doctor run without a graph")
        }
        Command::Migrate(_) => unreachable!("migrate runs through the registry's dispatcher"),
        Command::Schema { .. } => unreachable!("schema runs without a graph"),
        Command::Version { .. } => unreachable!("version runs without a graph"),
        Command::Serve(c) => serve_cli::run(root, actor, gate.as_ref(), &c),
    }
}

/// Whether `s` looks like a flag (`-x`, `--name-2`), not typed text that
/// happens to start with a dash.
fn flag_token(s: &str) -> bool {
    let name = s.strip_prefix("--").or_else(|| s.strip_prefix('-'));
    name.is_some_and(|n| {
        n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

/// A parse error in words, naming the argument but never quoting a value
/// that was typed: free-text values may contain secrets.
fn usage_message(e: &clap::Error) -> String {
    use clap::error::{ContextKind, ContextValue, ErrorKind as Kind};
    let named = |kind| match e.get(kind) {
        Some(ContextValue::String(s)) => Some(s.clone()),
        Some(ContextValue::Strings(v)) => Some(v.join(", ")),
        _ => None,
    };
    let (what, arg) = match e.kind() {
        Kind::InvalidValue | Kind::ValueValidation => {
            let empty = matches!(
                e.get(ContextKind::InvalidValue),
                Some(ContextValue::String(v)) if v.is_empty()
            ) || e.get(ContextKind::InvalidValue).is_none();
            let what = if empty {
                "missing value for"
            } else {
                "invalid value for"
            };
            (what, named(ContextKind::InvalidArg))
        }
        // A typed flag is named, without anything after `=`; a stray
        // positional is typed text, so it isn't quoted.
        // What was typed is never echoed: a flag-looking word can be a
        // secret too. Clap's suggestion is a real flag, so it's named.
        Kind::UnknownArgument => match named(ContextKind::SuggestedArg) {
            Some(s) => ("unknown argument; did you mean", Some(s)),
            None if named(ContextKind::InvalidArg).is_some_and(|a| flag_token(&a)) => {
                ("unknown argument", None)
            }
            None => ("unexpected extra argument", None),
        },
        Kind::MissingRequiredArgument => {
            ("missing required argument", named(ContextKind::InvalidArg))
        }
        Kind::InvalidSubcommand => ("unknown command", None),
        Kind::MissingSubcommand | Kind::DisplayHelpOnMissingArgumentOrSubcommand => {
            ("missing command", None)
        }
        Kind::ArgumentConflict => {
            let arg = named(ContextKind::InvalidArg);
            let prior = named(ContextKind::PriorArg);
            if arg.is_some() && arg == prior {
                ("given more than once:", arg)
            } else {
                // Clap supplies declared argument names here, including
                // value placeholders, never the values that were typed.
                let args = match (arg, prior) {
                    (Some(a), Some(b)) => Some(format!("{a} with {b}")),
                    (a, b) => a.or(b),
                };
                ("conflicting arguments", args)
            }
        }
        Kind::TooManyValues | Kind::TooFewValues | Kind::WrongNumberOfValues => {
            ("wrong number of values for", named(ContextKind::InvalidArg))
        }
        _ => ("invalid arguments", None),
    };
    let message = match arg {
        Some(a) => format!("{what} {a}"),
        None => what.to_string(),
    };
    // A flag's allowed values are its own, not what was typed.
    match (e.kind(), named(ContextKind::ValidValue)) {
        (Kind::InvalidValue, Some(valid)) if !valid.is_empty() => {
            format!("{message}; expected one of: {valid}")
        }
        _ => message,
    }
}

/// The command a failed parse names, as typed words that are real
/// commands (`claim`, `msg send`), for its help hint; empty for none.
fn help_target(args: &[OsString]) -> String {
    let mut cmd = Cli::command();
    let mut words: Vec<String> = Vec::new();
    let mut rest = args.iter().skip(1).filter_map(|a| a.to_str());
    while let Some(w) = rest.next() {
        match w {
            // After `--` every word is a value, never a command, even
            // where a global flag would take it as its own.
            "--root" | "-r" | "--as" => {
                if rest.next() == Some("--") {
                    break;
                }
            }
            "--" => break,
            w if w.starts_with('-') => {}
            w => match cmd.find_subcommand(w) {
                Some(sub) => {
                    words.push(sub.get_name().to_string());
                    cmd = sub.clone();
                }
                None => break,
            },
        }
    }
    words.join(" ")
}

/// The command a failed parse was for, as its schema names it: the first
/// word that isn't a global flag or its value.
fn command_named(args: &[OsString]) -> &'static str {
    let mut words = Vec::new();
    let mut rest = args.iter().skip(1).filter_map(|a| a.to_str());
    while let Some(w) = rest.next() {
        match w {
            "--root" | "-r" | "--as" => {
                rest.next();
            }
            w if w.starts_with('-') => {}
            w => words.push(w),
        }
        if words.len() == 2 {
            break;
        }
    }
    // `msg send`, `store restore` and the like have a schema per
    // subcommand: any group schema::COMMANDS names as `<group>.<sub>`.
    let grouped = |w: &str| {
        schema::COMMANDS
            .iter()
            .any(|c| c.strip_prefix(w).is_some_and(|r| r.starts_with('.')))
    };
    match (words.first().copied(), words.get(1).copied()) {
        (Some(w), Some(sub)) if grouped(w) => schema::COMMANDS
            .iter()
            .copied()
            .find(|c| c.strip_prefix(w).and_then(|r| r.strip_prefix('.')) == Some(sub))
            .unwrap_or("cli"),
        (Some(w), _) => schema::COMMANDS
            .iter()
            .copied()
            .find(|c| *c == w)
            .unwrap_or("cli"),
        (None, _) => "cli",
    }
}

/// The traceparent this command's records carry: the flag, else a valid
/// `$TRACEPARENT`, except that a long-running process (a server, a
/// continuous supervisor, a watch) takes only the flag, so a variable
/// inherited from whoever started it doesn't stamp days of other
/// callers' records.
fn record_traceparent(cli: &Cli) -> Option<String> {
    if cli.traceparent.is_some() {
        return cli.traceparent.clone();
    }
    let long_running = match &cli.command {
        Command::Serve(serve_cli::ServeCommand::Serve(_))
        | Command::Msg(msg::MsgCommand::Watch(_)) => true,
        Command::Agents(agents::AgentsCommand::Up(a)) => !a.once,
        _ => false,
    };
    if long_running {
        return None;
    }
    std::env::var("TRACEPARENT")
        .ok()
        .filter(|t| mdkg_api::host::valid_traceparent(t))
}

fn main() -> ExitCode {
    // A `--read-only` ref-mode read's materialized graph folder, removed
    // when the command returns.
    let _materialized = mdkg_api::leases::bind::MaterializedGuard;
    let args: Vec<OsString> = std::env::args_os().collect();
    // The turn gate (H19), internal to the runner: before anything else,
    // so it opens no store, reads no config and runs no git before it
    // `exec`s the harness. Not a command: no envelope, no help.
    if args.len() > 3 && args[1] == "agents" && args[2] == "turn" && args[3] == "gate" {
        let code = mdkg_session::seam::live::gate(&args[4..]);
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    mdkg_format::program::set_from_arg0(args.first().map(OsString::as_os_str));
    // Clap names the binary from argv[0] in usage lines: the checked name,
    // so an argv[0] carrying odd text can't reach the help.
    let parsed: Vec<OsString> = std::iter::once(OsString::from(BIN.as_str()))
        .chain(args.iter().skip(1).cloned())
        .collect();
    // The matches too: the registry's dispatcher reads a moved operation's
    // request from them.
    // The tree is built once: the dispatcher's argument tables read the one
    // that parsed (`ops_exec::served::cli`).
    let mut command = Cli::command();
    let parsed = command
        .try_get_matches_from_mut(&parsed)
        .and_then(|m| Cli::from_arg_matches(&m).map(|cli| (cli, m)));
    ops_exec::served::keep_cli(command);
    let (mut cli, matches) = match parsed {
        Ok(parsed) => parsed,
        // Help and --version, named with the binary as invoked.
        Err(e) if !e.use_stderr() => {
            if BIN == mdkg_format::program::DEFAULT {
                e.print().ok();
            } else {
                print!("{}", output::localize_help(&e.render().to_string()));
            }
            return ExitCode::SUCCESS;
        }
        // Text mode too: clap's own text quotes what was typed, which
        // the output contract forbids (it may be a secret).
        Err(e) => {
            let json = args.iter().any(|a| a == "--json");
            let command = command_named(&args);
            let message = usage_message(&e);
            let help = match help_target(&args) {
                t if t.is_empty() => format!("run `{BIN} --help`"),
                t => format!("run `{BIN} {t} --help`"),
            };
            let d = Diagnostic::error(Code::UsageInvalidArguments, message).with_hint(help);
            return early_failure(command, json, d, 1);
        }
    };
    // `--read-only` is an allowlist (#17282): only these reads run under it,
    // so no other command, server or subprocess can write the store, the
    // graph or git with the flag set.
    cli.read_only |= dispatch::strict_preview_or_read(&cli.command);
    if cli.read_only && !dispatch::read_only_allowed(&cli.command) {
        let d = Diagnostic::error(
            Code::StoreReadOnly,
            format!(
                "`{}` doesn't run with --read-only. See `{BIN} --help` for eligible commands. Nothing ran.",
                cli.command.name().replace('.', " ")
            ),
        )
        .with_hint("run it without --read-only");
        return early_failure(cli.command.name(), cli.command.json(), d, 1);
    }
    if let Some(traceparent) = &cli.traceparent
        && !mdkg_api::host::valid_traceparent(traceparent)
    {
        let d = Diagnostic::error(
            Code::UsageInvalidArguments,
            "--traceparent takes a W3C traceparent \
             (`00-<32 hex trace id>-<16 hex parent id>-<2 hex flags>`, lowercase); nothing ran",
        )
        .with_hint(format!("run `{BIN} --help`"));
        return early_failure(cli.command.name(), cli.command.json(), d, 1);
    }
    if let Some(pid) = cli.as_caller_pid
        && let Err(d) = adopt_caller(&cli.command, pid, cli.root.as_deref())
    {
        let exit = d.exit_code();
        return early_failure(cli.command.name(), cli.command.json(), *d.diagnostic, exit);
    }
    // SIGTERM and SIGINT reach the git this process started, except a
    // signal the command takes over for a drain of its own: a stream
    // operation's, which stops its subscription (`dispatch::run_stream`).
    let streams =
        dispatch::moved(cli.command.name(), &matches).is_some_and(|op| op.stream.is_some());
    match &cli.command {
        _ if streams => {}
        Command::ReceiverQueueGuard { .. } | Command::Serve(serve_cli::ServeCommand::Serve(_)) => {}
        // A continuous supervisor drains on SIGTERM; `--once` doesn't.
        Command::Agents(agents::AgentsCommand::Up(a)) if !a.once => {
            signals::forward_to_git(signals::Forwarded::InterruptOnly);
            agents::register_term();
        }
        _ => signals::forward_to_git(signals::Forwarded::Both),
    }
    if let Command::ReceiverQueueGuard { spec, owner } = &cli.command {
        return ExitCode::from(mdkg_run::receiver::guard::run(spec, *owner));
    }
    // Git runs it inside a merge, on three temporary files: no graph, no
    // store.
    if let Command::MergeDriver(a) = &cli.command {
        return ExitCode::from(merge_driver::run(a));
    }
    mdkg_api::host::set_store_policy(cli.allow_store_upgrade, cli.read_only);
    if matches!(
        &cli.command,
        Command::Store(backup::StoreCommand::Snapshot { .. })
    ) {
        mdkg_api::host::allow_single_op_cli_capture();
    }
    if let Command::Schema { command, out } = &cli.command {
        return ExitCode::from(schema::run(command.as_deref(), out.as_deref()));
    }
    if let Command::Version { json } = cli.command {
        return ExitCode::from(version::run(json));
    }
    // Claude's apiKeyHelper runs it in the agent's folder: no graph needed.
    if let Command::Auth(a) = &cli.command {
        return ExitCode::from(auth::run(a));
    }
    // A harness runs hooks wherever its session is, graph or not: the hook
    // finds its graph itself and stays silent without one.
    if let Command::Hook(a) = &cli.command {
        return ExitCode::from(hook::run(cli.root.as_deref(), cli.actor.clone(), a));
    }
    // serve's commands that need no graph run here; the rest go on.
    if let Command::Serve(c) = &cli.command
        && let Some(exit) = serve_cli::early(
            cli.root.as_deref(),
            cli.actor.clone().or_else(|| caller().actor.clone()),
            c,
        )
    {
        return ExitCode::from(exit);
    }
    // Under --as-caller-pid, the caller's folder: its turn's worktree, or
    // in no turn its own working folder.
    let root = match (&cli.root, &caller().cwd) {
        (Some(r), _) => std::path::absolute(r).unwrap_or_else(|_| r.clone()),
        (None, Some(cwd)) => cwd.clone(),
        (None, None) => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    // Resolve `..` and symlinks, so node paths come out relative to the
    // root however it was spelled.
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    // A routed checkout (REACH1) sends its graph operations to its graph's
    // store on another machine, before anything here reads its graph or
    // store; a reach config that can't be read refuses ([`remote::route`]).
    match remote::route(&cli, &matches, &root) {
        Ok(None) => {}
        Ok(Some(route)) => return ExitCode::from(remote::run(cli, &matches, &root, route)),
        Err(e) => {
            return early_failure(
                cli.command.name(),
                cli.command.json(),
                *e.diagnostic,
                e.kind.exit_code(),
            );
        }
    }
    // Topology discovery below already uses --attr-source. Diagnose an old
    // Git before that discovery, including for install --undo.
    if matches!(cli.command, Command::Install { .. })
        && let Err(e) = mdkg_api::doctor::require_git()
    {
        let exit = e.exit_code();
        return early_failure(cli.command.name(), cli.command.json(), *e.diagnostic, exit);
    }
    // `agents up` lets only a freeze a graph writer mid-commit leaves
    // through, and waits for it a bounded time once its config is read (a
    // reload re-exec meets one; coordination.agents.sync_lock_wait_s).
    // Every other freeze refuses here, before any config parse.
    let up = matches!(&cli.command, Command::Agents(agents::AgentsCommand::Up(_)));
    if dispatch::writes_graph(&cli.command)
        && let Err(e) = if up {
            mdkg_api::graph_repair::require_writable_or_mid_commit(
                &root,
                coord::git_config_files().as_deref(),
            )
        } else {
            mdkg_api::graph_repair::require_writable(&root, coord::git_config_files().as_deref())
        }
    {
        // A hand-made graph checkout: init also names `init --setup`.
        let e = match &cli.command {
            Command::Init(a) => mdkg_api::init::layout_hint(&root, &a.request(), e),
            _ => e,
        };
        let exit = e.exit_code();
        return early_failure(cli.command.name(), cli.command.json(), *e.diagnostic, exit);
    }
    // MCP mutations enter through this same command dispatch. Hold the graph
    // stable from before config/node reads through their last write and commit.
    // Install owns setup/refresh locks; agents up must not lock out its children.
    let _graph_write = if dispatch::writes_graph(&cli.command)
        && !matches!(
            &cli.command,
            Command::Install { .. } | Command::Agents(agents::AgentsCommand::Up(_))
        ) {
        match mdkg_api::graph_repair::lock_writer(&root, coord::git_config_files().as_deref()) {
            Ok(guard) => guard,
            Err(e) => {
                let exit = e.exit_code();
                return early_failure(cli.command.name(), cli.command.json(), *e.diagnostic, exit);
            }
        }
    } else {
        None
    };
    // `config show`, `agents list`, `doctor`, verifying a
    // bundle, `guard` and `init` are folder operations: they run through
    // the registry, in the folder, with no graph opened, where there's no
    // graph or repository at all.
    // So is `install` in ref mode, or moving to or from it: the graph is
    // the graph ref, or about to be, so the checkout's config gate doesn't
    // apply.
    if (matches!(
        &cli.command,
        Command::Config(_)
            | Command::Context(
                context::ContextCommand::Pin { .. }
                    | context::ContextCommand::Unpin { .. }
                    | context::ContextCommand::Render { .. }
            )
            | Command::Agents(agents::AgentsCommand::List { .. })
            | Command::Doctor(_)
            | Command::Guard(_)
            | Command::Init(_)
            | Command::Store(
                backup::StoreCommand::Snapshot { .. } | backup::StoreCommand::Verify { .. }
            )
            | Command::Verify {
                bundle: Some(_),
                ..
            }
    ) || matches!(&cli.command, Command::Install(a) if a.installs_ref_mode(&root)))
        && let Some(op) = dispatch::moved(cli.command.name(), &matches)
    {
        let doctor_root;
        let root = if matches!(op.name, "doctor.all" | "doctor.repair") && cli.root.is_none() {
            doctor_root = mdkg_api::doctor::find_root(&root);
            &doctor_root
        } else {
            &root
        };
        let global = dispatch::Global {
            root,
            actor_named: cli.actor.is_some() || caller().actor.is_some(),
            actor_override: cli.actor.is_some(),
            actor: cli
                .actor
                .clone()
                .or_else(|| caller().actor.clone())
                .filter(|a| !a.trim().is_empty()),
            caller: caller().clone(),
            json: cli.command.json(),
            options: dispatch::options(mdkg_api::Upgrade::for_this_process(), cli.read_only),
        };
        return ExitCode::from(match &cli.command {
            Command::Config(_) => config_cmd::run_moved(op, &matches, global),
            Command::Context(c) => context::run_moved(op, &matches, global, c),
            Command::Agents(_) => agents::run_moved(op, &matches, global),
            Command::Verify { .. } => verify::run_moved(op, &matches, global),
            Command::Guard(_) => guard::run_moved(op, &matches, global),
            Command::Store(_) => backup::run_moved(op, &matches, global),
            Command::Init(a) => init::run_moved(op, a, global),
            Command::Install(a) => run::run_moved(op, a, global),
            _ => doctor::run_moved(op, &matches, global),
        });
    }
    // In ref mode the graph ref is the graph, whatever this checkout's
    // `.mdkg` holds (#7923, #7946, #10886): with no --root it's the
    // repository top, even from a subfolder, and an explicit --root must name
    // a registered graph (#7928). Install and migrate read the checkout's
    // prospective config, as before.
    let stdio =
        matches!(&cli.command, Command::Serve(serve_cli::ServeCommand::Serve(a)) if a.stdio);
    let ref_top = if matches!(&cli.command, Command::Install { .. } | Command::Migrate(_)) {
        None
    } else {
        match ref_mode_probe(&root, coord::git_config_files().as_deref()) {
            RefProbe::Ref(top) => Some(top),
            RefProbe::Checkout => None,
            // Git can't read the repository, so its mode can't be known:
            // the checkout's own gate and the command's diagnostics decide.
            RefProbe::Unreadable(_) => None,
            // A server still starts, and each tool's call refuses with this
            // reason as its own gate meets it.
            RefProbe::Broken(_) if matches!(cli.command, Command::Mcp) => None,
            // Ref mode may be configured: no checkout copy stands in.
            RefProbe::Broken(e) => {
                return serve_cli::startup_failure(&cli.command, e);
            }
        }
    };
    // Agents start an MCP server wherever their session started, often a
    // subfolder, so `mcp` looks upward for the graph, as git does.
    let root = match (&cli.command, &cli.root, &ref_top) {
        (_, None, Some(top)) => top.clone(),
        (Command::Mcp, None, None) => root
            .ancestors()
            .find(|dir| config::has_config(dir))
            .map_or(root.clone(), Path::to_path_buf),
        _ => root,
    };
    // A graph checkout that needs repair leaves both status commands
    // answering, with the repair state as a warning; in the graph checkout
    // itself, a config it can't trust isn't read at all
    // ([`graph_repair::status_gate`]). Writes stay refused above.
    // Only checkout mode has a graph checkout to freeze: in ref mode the
    // graph is the ref, and a `.worktrees/graph` view is a detached,
    // read-only convenience that no command writes through.
    if ref_top.is_none()
        && matches!(
            &cli.command,
            Command::Status { .. } | Command::Agents(agents::AgentsCommand::Status { .. })
        )
    {
        match mdkg_api::doctor::inspect_graph_checkout(&root, coord::git_config_files().as_deref())
        {
            Ok(Some(state)) => graph_repair::status_gate(&root, cli.command.name(), &state),
            Ok(None) => (),
            Err(e) => {
                return serve_cli::startup_failure(&cli.command, e);
            }
        }
    }
    // Ref mode: one committed authority read stands in for the checkout's
    // config, whether that's absent, stale or malformed (#7946). It runs the
    // committed reader's format checks, and MCP keeps it for its identity
    // (#7987).
    // Coordination commands (leases and mail) read only the committed
    // config, so a broken agent definition never refuses them (#15433,
    // #15706); every other command reads the whole authority.
    let coordination = stdio
        || matches!(
            &cli.command,
            Command::Claim { .. }
                | Command::Renew { .. }
                | Command::Release { .. }
                | Command::Lease(_)
                | Command::Msg(_)
        );
    // A root graph registered in a folder ref mode doesn't read is named
    // before the gate reads that folder (#16095, Terra #16224). An MCP
    // server still starts, with no gate read (that folder may hold no
    // config), and each tool's call refuses with it (Terra #16243, #16260).
    let mut mcp_unbound = false;
    if let Some(top) = &ref_top
        && let Err(e) = mdkg_api::config::check_ref_root_folder(top)
    {
        if matches!(cli.command, Command::Mcp) {
            mcp_unbound = true;
            mcp::UNBOUND.set(*e.diagnostic).ok();
        } else {
            return serve_cli::startup_failure(&cli.command, e);
        }
    }
    let gate = if ref_top.is_some() && !mcp_unbound {
        let read = if coordination {
            mdkg_session::orchestration::config_authority(&root)
        } else {
            mdkg_session::orchestration::authority(&root)
        };
        match read {
            Ok(authority) => Some(authority),
            Err(e) => {
                let e = run::graph_error(e);
                return serve_cli::startup_failure(&cli.command, e);
            }
        }
    } else {
        None
    };
    // Ref mode (`mdkg.graph.ref` set): the graph is the graph ref, read
    // from the cache, and every graph command runs against it, never this
    // checkout's `.mdkg` (edd-01a18867). Setup, launcher and store commands
    // keep the checkout, as do the servers: their served calls run the CLI,
    // which binds the graph itself, and git, the store and the machine-local
    // config are found from the checkout, never the cache. `msg list`
    // reads only the store, read-only, and never the graph: a bind could
    // replay a pending graph intent, which writes (edd-01a1a1f1 L3).
    // `refs` reads the graph ref's tip itself, read-only, and writes
    // nothing: no cache refresh and no replay.
    // The kernel opens a graph by its checkout's top in either mode
    // (`Kernel::open`), never by the cache, so a moved operation is
    // dispatched with the checkout, after the bind below has refreshed the
    // cache and replayed any pending intent as it does for every command.
    let checkout = root.clone();
    let root = if dispatch::skips_binding(&cli.command) {
        root
    } else {
        // A `--read-only` read writes nothing in the clone: no refresh, no
        // replay (RULINGS1118). Status never replays an intent.
        let bound = if cli.read_only {
            coord::graph_git::bind_read_only(
                &root,
                matches!(&cli.command, Command::Goal(GoalCommand::Next { .. })),
            )
        } else if matches!(&cli.command, Command::Status { .. }) {
            coord::graph_git::bind_status(&root)
        } else {
            coord::graph_git::bind(&root)
        };
        match bound {
            Ok(Some(cache)) => cache,
            Ok(None) => root,
            Err(e) => {
                return serve_cli::startup_failure(&cli.command, e);
            }
        }
    };
    // A status command that can't trust the graph checkout's config reads
    // none of it, its version included.
    let unread = graph_repair::config_unread().is_some();
    // An MCP server starts in a folder with no graph yet, as an attached
    // session arrives there: its `graph_init` tool starts one, and every
    // graph tool's own call refuses with config.missing until then.
    let mcp_ungraphed = matches!(cli.command, Command::Mcp)
        && gate.is_none()
        && !mcp_unbound
        && !unread
        && !config::has_config(&root);
    if gate.is_none()
        && !mcp_unbound
        && !unread
        && !mcp_ungraphed
        && !matches!(cli.command, Command::Migrate(_))
        && !config::has_config(&root)
    {
        let d = Diagnostic::error(
            Code::ConfigMissing,
            format!("no .mdkg/config.json at {}", root.display()),
        )
        .with_hint(mdkg_api::init::missing_config_hint(
            &root,
            mdkg_api::setup::entry_limit(&config_cmd::caller_env()),
        ));
        return serve_cli::startup_failure(
            &cli.command,
            mdkg_api::GraphError::new(mdkg_api::ErrorKind::Usage, d),
        );
    }
    // A config this build can't read (a newer `schema_version` or format)
    // is refused here, before any command writes a store, a record, a
    // worktree or a plan: a released binary can't learn the refusal later.
    // init, doctor, version, schema, auth and a bundle's verify returned
    // above. A store's verify opens the store, so it's checked too; migrate
    // checks its legacy checkout in the kernel's migration handler.
    let checked = match cli.command {
        // The gate's authority read ran these checks on committed config.
        _ if gate.is_some() => Ok(()),
        // Every tool's child refuses at the folder check.
        _ if mcp_unbound => Ok(()),
        _ if unread => Ok(()),
        // Every tool's call refuses with config.missing.
        _ if mcp_ungraphed => Ok(()),
        Command::Migrate(_) => Ok(()),
        _ => config::check_version(&root),
    };
    if let Err(e) = checked {
        return serve_cli::startup_failure(&cli.command, e);
    }
    // Nobody acts as a human, a role or a turn, in any command:
    // the actor is resolved as every command resolves it (`--as`, then
    // `$MDKG_ACTOR`, then the worktree's folder name) and checked once.
    // As `Repo::actor` resolves it (coord::named_actor): a blank `--as`
    // hides `$MDKG_ACTOR`.
    let named =
        mdkg_ops::caller::named(cli.actor.as_deref(), caller().actor.as_deref()).map(|(a, _)| a);
    // A named actor is used as named; only the default needs the worktree,
    // so a named one costs no git checks here ([`dispatch::actor`]).
    let mcp = matches!(cli.command, Command::Mcp);
    let (actor, no_default) = dispatch::actor(&named, mcp, &root, cli.actor.clone());
    // A human acks their own mail, reads their own mailbox, reads threads
    // and leaves rooms (orchestrator, 2026-10-21); those commands check it
    // themselves. A person also makes ledger ops and runs `done
    // --residual` (edd-01a1878e, A27 rule 4 and A29; the orchestrator on
    // #11043), which are refused inside a turn where they're judged, and
    // sends mail unsigned, outside a turn, while no person is enforced
    // (DECISION 39, 2026-11-04; `msg send` checks both). A person cancels
    // a queue item, someone else's claim included (K2), and records a
    // wave's receipt outside a turn (WAVERCPTREQ). Nothing else runs as a
    // human.
    let human = named
        .as_deref()
        .is_some_and(mdkg_api::actor::has_person_prefix);
    // A person's ledger ops take the exact lowercase `human:` only, the
    // spelling the ledger classes as a person and checks turns for, and a
    // well-formed mailbox name after it, since the name is written into
    // the ledger and the node's `# Ledger` section; any other is refused
    // below as `msg.human_actor` (Terra's #11173 and #11205).
    let person = named.as_deref().is_some_and(mdkg_api::actor::is_person);
    let human_ack = (matches!(
        &cli.command,
        Command::Msg(
            msg::MsgCommand::Ack(_)
                | msg::MsgCommand::Inbox(_)
                | msg::MsgCommand::Pending(_)
                | msg::MsgCommand::Digest(_)
                | msg::MsgCommand::Wait(_)
                | msg::MsgCommand::Thread(_)
                | msg::MsgCommand::Answered(_)
                | msg::MsgCommand::Watch(_)
                | msg::MsgCommand::List(_)
                | msg::MsgCommand::Health(_)
                | msg::MsgCommand::Stats(_)
        ) | Command::Room(msg::RoomCommand::Leave(_))
            | Command::Channel(msg::RoomCommand::Leave(_))
    ) && human)
        || (matches!(
            &cli.command,
            Command::Entry(_)
                | Command::Done {
                    residual: Some(_),
                    ..
                }
        ) && person)
        || (matches!(&cli.command, Command::Msg(msg::MsgCommand::Send(_))) && person)
        || (matches!(
            &cli.command,
            Command::Queue(queue::QueueCommand::Cancel { .. })
                | Command::Main(code_main::MainCommand::Wave { .. })
        ) && person)
        // An actor named `graph:*` that an older build allowed still reads,
        // acks and leaves, so mail delivered to it isn't stranded; the
        // command checks it reads only its own mailboxes.
        || (matches!(
            &cli.command,
            Command::Msg(
                msg::MsgCommand::Ack(_)
                    | msg::MsgCommand::Inbox(_)
                    | msg::MsgCommand::Pending(_)
                    | msg::MsgCommand::Digest(_)
                    | msg::MsgCommand::Wait(_)
                    | msg::MsgCommand::Thread(_)
            ) | Command::Room(msg::RoomCommand::Leave(_))
                | Command::Channel(msg::RoomCommand::Leave(_))
        ) && actor.as_deref().is_some_and(mdkg_api::actor::names_another_graph));
    if !human_ack
        && let Some(actor) = &actor
        && let Err(e) = mdkg_api::actor::check_actor(actor)
    {
        let mut d = *e.diagnostic;
        if named.is_none() {
            // Nobody named this actor: it's the worktree's folder name.
            d.message = format!(
                "the actor defaults to this worktree's folder name `{actor}`, which no actor can be"
            );
            d.hint = Some("pass --as <name> or set $MDKG_ACTOR".into());
        } else if cli.actor.is_none() && mdkg_api::actor::has_person_prefix(actor) {
            // A human who exported $MDKG_ACTOR for acks and reads.
            d.hint = Some(format!(
                "{}; for other commands, unset $MDKG_ACTOR (or pass --as '')",
                d.hint.unwrap_or_default()
            ));
        }
        return early_failure(cli.command.name(), cli.command.json(), d, 1);
    }
    mdkg_api::host::set_record_context(actor.as_deref(), record_traceparent(&cli).as_deref());
    // The one dispatcher over the registry: an operation whose family has
    // moved into the kernel's library runs there; the rest run their arms.
    // `room <verb>` is the older name of `channel <verb>`: one operation.
    let route = match &cli.command {
        Command::Room(r) => r.channel_name(),
        command => command.name(),
    };
    if let Some(op) = dispatch::moved(route, &matches) {
        if let Some(code) = dispatch::unnamed(op, &actor, no_default, cli.command.json()) {
            return ExitCode::from(code);
        }
        let global = dispatch::Global {
            root: &checkout,
            actor,
            actor_named: named.is_some(),
            actor_override: cli.actor.is_some(),
            caller: caller().clone(),
            json: cli.command.json(),
            options: dispatch::options(mdkg_api::Upgrade::for_this_process(), cli.read_only),
        };
        return ExitCode::from(run_moved(cli.command, op, &matches, global));
    }
    ExitCode::from(run(cli, &root, gate))
}

/// Runs `command`, which `op` names, through its family's dispatch: main's
/// in-process run, and a routed checkout's ([`remote::run`]).
pub(crate) fn run_moved(
    command: Command,
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: dispatch::Global<'_>,
) -> u8 {
    match command {
        Command::Agents(_) => agents::run_moved(op, matches, global),
        Command::Install(a) => run::run_moved(op, &a, global),
        Command::Msg(m) => msg::moved::run_moved(op, msg::moved::Moved::Msg(Box::new(m)), global),
        Command::Channel(r) => {
            msg::moved::run_moved(op, msg::moved::Moved::Channel(r, false), global)
        }
        Command::Room(r) => msg::moved::run_moved(op, msg::moved::Moved::Channel(r, true), global),
        Command::Update { .. }
        | Command::Done { .. }
        | Command::New(_)
        | Command::Batch { .. }
        | Command::Format { .. }
        | Command::Retype { .. }
        | Command::Next { .. }
        | Command::Goal(_) => write::run_moved(op, matches, global),
        Command::Status { .. }
        | Command::Lease(_)
        | Command::Claim { .. }
        | Command::Holds { .. }
        | Command::Renew { .. }
        | Command::Release { .. }
        | Command::Sync { .. }
        | Command::Abandon { .. } => coord::run_moved(op, matches, global),
        Command::Migrate(_) => dispatch::run_decoded(op, matches, global, migrate_cli::print),
        Command::Work(_) => dispatch::run_decoded(op, matches, global, work::print_localize),
        Command::Graph(_) => graph::run_moved(op, matches, global),
        Command::Scratch(_) => scratch::run_moved(op, matches, global),
        Command::Main(m) => code_main::run_moved(op, matches, global, &m),
        Command::Session(s) => session::run_moved(op, matches, global, &s),
        Command::Queue(q) => queue::run_moved(op, matches, global, &q),
        Command::Events(e) => events::run_moved(op, matches, global, &e),
        Command::Index(c) => derived::run_moved(op, matches, global, &c),
        Command::Export { .. } => export::run_moved(op, matches, global),
        Command::Anchor { .. } => anchor::run_moved(op, matches, global),
        Command::List { .. } => read::run_list(op, matches, global),
        Command::Show { .. } => read::run_show(op, matches, global),
        Command::Search(_) => search::run_moved(op, matches, global),
        Command::Handover(_) => pack::handover(op, matches, global),
        Command::Orient(_) => pack::orient(op, matches, global),
        Command::Pack(_) => pack::run_moved(op, matches, global),
        Command::Req(_) => req::run_moved(op, matches, global),
        Command::Validate {
            quiet, warnings, ..
        } => {
            let shown = if quiet {
                read::Warnings::None
            } else if warnings {
                read::Warnings::All
            } else {
                read::Warnings::Summary
            };
            read::run_moved_validate(op, matches, global, shown)
        }
        Command::Verify { .. } => verify::run_moved(op, matches, global),
        Command::Store(_) => backup::run_moved(op, matches, global),
        Command::Source(_) => source::run_moved(op, matches, global),
        Command::Skills(s) => skills::run_moved(op, matches, global, &s),
        Command::Context(c) => context::run_moved(op, matches, global, &c),
        Command::Entry(c) => entry::run_moved(op, matches, global, &c),
        Command::Node(n) => coord::node_edit::run_moved(op, global, &n),
        _ => dispatch::run(op, matches, global),
    }
}

#[cfg(test)]
#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
