//! The one dispatcher over the registry (one kernel, many interfaces,
//! 2026-11-12), for each interface this binary serves: the CLI, MCP and
//! serve. An operation that has its handler runs in this process through
//! the kernel's library ([`call`]), from the request the interface binds
//! itself: the CLI from its parsed arguments, MCP from a tool call's
//! arguments, serve from a request's path values and body or query.
//! Every interface answers with the envelope the CLI prints. An operation
//! without a handler falls through to the CLI's own arm; MCP and serve
//! refuse it. No code here is any one operation's.

#![deny(dead_code, unused)]

use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use clap::ArgMatches;
use clap::parser::ValueSource;
use mdkg_api::{
    Caller, Code, ErrorKind, FilesLock, Graph, GraphError, Kernel, OpSpec, OpenOptions, Options,
    Request, Scope, Transport,
};
use mdkg_ops::registry::Arg;
use serde_json::{Map, Value};

use crate::ops_exec::served::{cli, cli_request_args, is_text_file};
use crate::{
    Command, GoalCommand, agents, code_main, context, coord, entry, msg, output, skills, work,
};

/// The operation the command named `name` (its dotted words, as
/// `Command::name` gives them), parsed as `matches`, runs as, when it has
/// its handler (a stream's opens its subscription). A row that requires a flag value (`doctor --only store`)
/// is the command only when given that value, and is preferred to the
/// command's own row when it is.
pub(crate) fn moved(name: &str, matches: &ArgMatches) -> Option<&'static OpSpec> {
    moved_in(crate::registry::ops(), name, matches)
}

fn moved_in(ops: &'static [OpSpec], name: &str, matches: &ArgMatches) -> Option<&'static OpSpec> {
    let named = |op: &&OpSpec| {
        (op.handler.is_some() || op.stream.is_some()) && name.split('.').eq(op.cli.iter().copied())
    };
    ops.iter()
        .filter(named)
        .find(|op| op.when.is_some() && given(op, matches))
        .or_else(|| ops.iter().filter(named).find(|op| op.when.is_none()))
}

/// Whether `matches` gives the flag value `op` requires, on its command.
fn given(op: &OpSpec, matches: &ArgMatches) -> bool {
    let Some(when) = op.when else {
        return true;
    };
    // By the subcommand parsed, not by name: matches with none (another
    // command's) have no subcommand to ask for.
    let mut m = matches;
    for word in op.cli {
        match m.subcommand() {
            Some((name, sub)) if name == *word => m = sub,
            _ => return false,
        }
    }
    m.try_get_raw(when.arg)
        .ok()
        .flatten()
        .and_then(|mut values| values.next())
        .is_some_and(|value| value == OsStr::new(when.value))
}

pub(crate) fn is_early_folder_op(command: &Command, root: &Path) -> bool {
    matches!(
        command,
        Command::Config(_)
            | Command::Context(
                context::ContextCommand::Pin { .. }
                    | context::ContextCommand::Unpin { .. }
                    | context::ContextCommand::Prune { .. }
                    | context::ContextCommand::Render { .. }
            )
            | Command::Agents(agents::AgentsCommand::List { .. })
            | Command::Doctor(_)
            | Command::Graph(crate::graph::GraphCommand::MigrateRef { .. })
            | Command::Guard(_)
            | Command::Init(_)
            | Command::Store(
                crate::backup::StoreCommand::Snapshot { .. }
                    | crate::backup::StoreCommand::Verify { .. }
            )
            | Command::Verify {
                bundle: Some(_),
                ..
            }
    ) || matches!(command, Command::Install(a) if a.installs_ref_mode(root))
}

pub(crate) fn skips_ref_probe(command: &Command) -> bool {
    matches!(
        command,
        Command::Install { .. }
            | Command::Migrate(_)
            | Command::Graph(crate::graph::GraphCommand::MigrateRef { .. })
    )
}

pub(crate) fn strict_preview_or_read(command: &Command) -> bool {
    matches!(
        command,
        Command::Main(code_main::MainCommand::Wave { dry_run: true, .. })
            | Command::Graph(crate::graph::GraphCommand::MigrateRef { dry_run: true, .. })
    )
}

/// Handover previews and orientation bind the committed graph tip themselves.
/// Their query-only store reads inherit the caller's explicit store policy.
pub(crate) fn skips_graph_cache_preparation(command: &Command) -> bool {
    strict_preview_or_read(command)
        || matches!(command, Command::Handover(args) if args.dry_run)
        || matches!(
            command,
            Command::Orient(_) | Command::Entry(entry::EntryCommand::Standing { .. })
        )
}

/// Commands with their own graph binding or no graph-file reads.
pub(crate) fn skips_binding(command: &Command) -> bool {
    matches!(
        command,
        Command::Handover(_)
            | Command::Orient(_)
            | Command::Install { .. }
            | Command::Msg(msg::MsgCommand::List(_))
            | Command::Mcp
            | Command::Serve(_)
            | Command::Agents(_)
            | Command::Migrate(_)
            | Command::Store(_)
            | Command::Auth(_)
            | Command::Version { .. }
            | Command::Schema { .. }
            | Command::Refs(_)
            | Command::Graph(
                crate::graph::GraphCommand::MigrateRef { .. }
                    | crate::graph::GraphCommand::Conflicts { .. },
            )
    ) || skips_graph_cache_preparation(command)
}

/// Commands whose graph binding in ref mode must write nothing: no pending
/// intent replay, no cache refresh, and no lock file created.
pub(crate) fn non_writing_graph_bind(command: &Command) -> bool {
    match command {
        Command::Config(c) => !c.writes_graph(),
        Command::Context(c) => !c.writes(),
        Command::Work(work::WorkCommand::Localize(a)) => a.dry_run,
        Command::Graph(crate::graph::GraphCommand::Remote(
            crate::graph::sync::RemoteCommand::Approve { dry_run: true, .. },
        )) => true,
        Command::Skills(
            skills::SkillsCommand::Sync { dry_run: true, .. }
            | skills::SkillsCommand::List(_)
            | skills::SkillsCommand::Show { .. }
            | skills::SkillsCommand::Validate { .. },
        ) => true,
        Command::Batch { dry: true, .. }
        | Command::Format { write: false, .. }
        | Command::Validate { .. } => true,
        // A report: it reads the coordinator's log, binds the committed
        // graph tip and leaves a pending graph write to a writer (B1).
        Command::Lease(coord::LeaseCommand::Stats { .. }) => true,
        Command::Entry(entry::EntryCommand::GateMany(_) | entry::EntryCommand::LandingOrder(_)) => {
            true
        }
        Command::Msg(msg::MsgCommand::Inbox(a)) => a.no_mark,
        Command::Msg(msg::MsgCommand::Wait(a)) => a.no_mark && a.watch.is_none(),
        Command::Msg(msg::MsgCommand::Thread(a)) => a.no_mark,
        Command::Msg(
            msg::MsgCommand::Pending(_)
            | msg::MsgCommand::Answered(_)
            | msg::MsgCommand::Digest(_)
            | msg::MsgCommand::Decisions { .. }
            | msg::MsgCommand::Health(_)
            | msg::MsgCommand::Stats(_),
        ) => true,
        _ => false,
    }
}

/// Only graph writers reclaim abandoned temporary graphs. A write operation
/// in the registry may still be a preview, such as format without --write.
pub(crate) fn sweeps(command: &Command, read_only: bool, reports: bool) -> bool {
    !read_only && !reports && writes_graph(command) && !non_writing_graph_bind(command)
}

#[cfg(test)]
mod sweep_tests;

/// Reports bind the committed tip without replaying a pending write.
pub(crate) fn reports(command: &Command, matches: &ArgMatches) -> bool {
    moved(route(command), matches).is_some_and(mdkg_api::kernel::reports)
}

/// The command's name as the dispatcher routes it: `room <verb>` is the
/// older name of `channel <verb>`, one operation. Every lookup of a
/// command's operation goes through this, so the alias is never a
/// different (unknown) operation to one check and the operation to another.
pub(crate) fn route(command: &Command) -> &'static str {
    match command {
        Command::Room(r) => r.channel_name(),
        command => command.name(),
    }
}

/// Commands that can mutate graph files.
/// Keep this before config parsing: checkout damage may include config.json.
/// Doctor --repair only writes clone-local Git identity, so it stays out
/// of this set and can repair the missing identity diagnosed by the gate.
pub(crate) fn writes_graph(command: &Command) -> bool {
    match command {
        Command::Config(c) => return c.writes_graph(),
        Command::Context(c) => return c.writes(),
        Command::Work(work::WorkCommand::Localize(a)) => return !a.dry_run,
        Command::Install(a) => return !a.dry_run,
        Command::Init(a) => return !a.dry_run,
        Command::Agents(agents::AgentsCommand::Up(a)) => return !a.dry_run,
        _ => {}
    }
    matches!(
        command,
        Command::New(_)
            | Command::Batch { dry: false, .. }
            | Command::Done { .. }
            | Command::Update { .. }
            | Command::Goal(
                GoalCommand::Done { .. } | GoalCommand::Activate { .. } | GoalCommand::Pause { .. }
            )
            | Command::Format { write: true, .. }
            | Command::Retype { .. }
            | Command::Sync { .. }
            | Command::Anchor { .. }
            | Command::Node(coord::node_edit::NodeCommand::Save { .. })
            | Command::Agents(
                agents::AgentsCommand::Add(_)
                    | agents::AgentsCommand::Edit(_)
                    | agents::AgentsCommand::Rm { .. }
            )
            | Command::Skills(
                skills::SkillsCommand::Add { .. }
                    | skills::SkillsCommand::Sync { dry_run: false, .. }
            )
    )
}

/// Preview commands that should inspect a registered graph checkout for
/// damage without creating `graph-worktree.lock` or recovering crashed
/// writer journals.
pub(crate) fn inspects_graph_checkout(command: &Command) -> bool {
    matches!(
        command,
        Command::Install(a) if a.dry_run
    ) || matches!(
        command,
        Command::Init(a) if a.dry_run
    ) || matches!(
        command,
        Command::Agents(agents::AgentsCommand::Up(a)) if a.dry_run
    ) || matches!(
        command,
        Command::Work(work::WorkCommand::Localize(a)) if a.dry_run
    ) || matches!(
        command,
        Command::Skills(skills::SkillsCommand::Sync { dry_run: true, .. })
    )
}

/// Runs the checkout write gate for writing commands or non-mutating
/// inspection for previews, returning any blocking error (with `init` layout
/// hint attached when applicable) and emitting pending-recovery notices.
pub(crate) fn check_graph_write_gate(
    command: &Command,
    root: &std::path::Path,
    git_config: Option<&[std::path::PathBuf]>,
    gate: mdkg_api::graph_repair::WriteGate,
) -> Result<(), mdkg_api::GraphError> {
    let res = if writes_graph(command) {
        let preflight = match command {
            // Plain init opens the store before creating a new ref and
            // needs no store at all when the graph already exists.
            Command::Init(a) => a.setup.is_some(),
            // Context checks policy when publishing a graph change. Only
            // a shared checkout can write a lock or recover a journal first.
            Command::Context(_) => mdkg_api::graph_repair::is_graph_checkout(root, git_config)?,
            Command::Install(a) => !a.request().unbound_rollback(root),
            _ => true,
        };
        if preflight {
            mdkg_api::store::preflight_upgrade(root)?;
        }
        mdkg_api::graph_repair::require_writable_gate(root, git_config, gate)
    } else if inspects_graph_checkout(command) {
        mdkg_api::graph_repair::inspect_writable(root, git_config).map(|warning| {
            if let Some(w) = warning {
                crate::output::notice(mdkg_format::Diagnostic::warning(
                    mdkg_format::Code::GraphCheckoutDirty,
                    w,
                ));
            }
        })
    } else {
        Ok(())
    };
    res.map_err(|e| match command {
        Command::Init(a) => mdkg_api::init::layout_hint(root, &a.request(), e),
        _ => e,
    })
}

/// The commands `--read-only` runs, listed in the flag's long help.
pub(crate) fn read_only_allowed(command: &Command) -> bool {
    if skips_graph_cache_preparation(command) {
        return true;
    }
    if let Command::Msg(msg::MsgCommand::Watch(watch)) = command {
        return watch.read_only_eligible();
    }
    if let Command::Agents(agents::AgentsCommand::Up(args)) = command {
        return args.dry_run;
    }
    if let Command::Agents(agents::AgentsCommand::Events(args)) = command {
        return !args.follow && args.wait.unwrap_or(0) == 0;
    }
    matches!(
        command,
        Command::Status { .. }
            | Command::Queue(crate::queue::QueueCommand::Due { .. })
            | Command::Verify { bundle: None, .. }
            | Command::Channel(msg::RoomCommand::List { .. })
            | Command::Room(msg::RoomCommand::List { .. })
            | Command::Events(crate::events::EventsCommand::Wait { .. })
            | Command::Show { .. }
            | Command::List { .. }
            | Command::Search(_)
            | Command::Goal(GoalCommand::Next { .. })
            | Command::Context(context::ContextCommand::Show { .. })
            | Command::Store(crate::backup::StoreCommand::Verify { .. })
            | Command::Main(code_main::MainCommand::Contains { .. })
            | Command::Main(code_main::MainCommand::Receipt { .. })
            | Command::Agents(agents::AgentsCommand::Status { .. })
            | Command::Session(
                crate::session::SessionCommand::Turns { .. }
                    | crate::session::SessionCommand::Events { .. }
            )
            | Command::Holds {
                holder: Some(_),
                ..
            }
            | Command::Entry(
                entry::EntryCommand::GateMany(_) | entry::EntryCommand::LandingOrder(_),
            )
            | Command::Msg(
                msg::MsgCommand::Inbox(_)
                    | msg::MsgCommand::Pending(_)
                    | msg::MsgCommand::Answered(_)
                    | msg::MsgCommand::Digest(_)
                    | msg::MsgCommand::Wait(_)
                    | msg::MsgCommand::Thread(_)
            )
    )
}

/// What a dispatched command runs with: the CLI's global options.
#[derive(Debug, Clone)]
pub(crate) struct Global<'a> {
    pub(crate) root: &'a Path,
    pub(crate) actor: Option<String>,
    pub(crate) actor_named: bool,
    pub(crate) actor_override: bool,
    pub(crate) caller: Caller,
    pub(crate) json: bool,
    pub(crate) options: OpenOptions,
}

/// The actor a command acts as: the one `named`, else the worktree's
/// folder name (`flag` is `--as`, which a blank value hides
/// `$MDKG_ACTOR` with), and why that default couldn't be had (the
/// repository at `root` didn't open). An unnamed MCP server (`mcp`)
/// resolves graph identity itself, never the folder name, so a folder like
/// `role:ops` doesn't stop it.
pub(crate) fn actor(
    named: &Option<String>,
    mcp: bool,
    root: &Path,
    flag: Option<String>,
) -> (Option<String>, Option<GraphError>) {
    match named {
        Some(_) => (named.clone(), None),
        None if mcp => (None, None),
        None => match crate::coord::Repo::open(root) {
            Ok(repo) => (Some(repo.actor(flag)), None),
            Err(e) => (None, Some(e)),
        },
    }
}

/// `op`'s refusal when it needs an actor, none was named, and the default
/// couldn't be had (`no_default`, from [`actor`]: the repository didn't
/// open), with the exit code; `None` when `op` runs. A coordination or
/// launcher operation refuses with that reason, printed as its command
/// printed it when it opened the repository itself. A graph-files
/// operation, which answers outside git once an actor is named,
/// runs on to the call's own refusal for a missing actor,
/// with the reason added to its hint ([`NO_ACTOR_HINT`]).
pub(crate) fn unnamed(
    op: &OpSpec,
    actor: &Option<String>,
    no_default: Option<GraphError>,
    json: bool,
) -> Option<u8> {
    let e = no_default.filter(|_| op.needs_actor && actor.is_none())?;
    if op.graph_files {
        let _ = NO_ACTOR_HINT.set(format!(
            "there's no default actor (this worktree's folder name): {}",
            e.diagnostic.message
        ));
        return None;
    }
    let failed: output::Report<()> = output::Report::failed(e);
    Some(output::emit(&op.cli.join("."), json, failed, |_| {}))
}

/// Why this process has no default actor, once [`unnamed`] found it for a
/// graph-files operation: each CLI call adds it to its refusal's hint
/// ([`mdkg_api::CallInputs::no_actor_hint`]).
static NO_ACTOR_HINT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// How a dispatched command opens its graph: the CLI's own upgrade rule,
/// passed through. `upgrade` is this process's
/// ([`mdkg_api::Upgrade::for_this_process`]): standalone, upgrading an
/// older store its machine doesn't mark managed; any store after
/// `--allow-store-upgrade`; none under a host's
/// `MDKG_REFUSE_STORE_UPGRADE`.
pub(crate) fn options(upgrade: mdkg_api::Upgrade, read_only: bool) -> OpenOptions {
    OpenOptions::default().upgrade(upgrade).read_only(read_only)
}

/// The graph at `root` as this process opens it for the kernel's library
/// calls that aren't registry operations ([`mdkg_api::kernel::Library`]:
/// the launcher's mail, the post-commit hook's release, a turn's claim):
/// this process's kernel, upgrade rule and `--read-only`.
pub(crate) fn library(root: &Path) -> mdkg_api::kernel::Library<'_> {
    mdkg_api::kernel::Library {
        kernel: kernel(),
        root,
        options: options(
            mdkg_api::Upgrade::for_this_process(),
            mdkg_api::store::store_writes_forbidden(),
        ),
    }
}

/// Runs `op` on the graph at `global.root` with the request `matches`
/// gives, and prints its report as every command does ([`output::emit`]).
pub(crate) fn run(op: &'static OpSpec, matches: &ArgMatches, global: Global<'_>) -> u8 {
    let json = global.json;
    let report = body_report(op, request(op, matches), global);
    output::emit(&op.cli.join("."), json, report, print)
}

/// [`run`] for a family that builds its request itself, from what its
/// command parsed (an op file's lines; flags its help hides, which the
/// operation refuses by name), and prints its own text: the request runs
/// through the handler the registry gives `op`, as every interface runs
/// it, and `print_data` gets its data decoded as `Data` in text mode
/// ([`emit_as`]). `--json` prints the envelope.
pub(crate) fn run_body<Data>(
    op: &'static OpSpec,
    body: Result<Value, GraphError>,
    global: Global<'_>,
    print_data: impl FnOnce(&Data),
) -> u8
where
    Data: serde::de::DeserializeOwned + serde::Serialize,
{
    let json = global.json;
    let report = body_report(op, body, global);
    emit_as(op, &op.cli.join("."), json, report, print_data)
}

/// The report of `body` run as `op` through its registry handler, on the
/// graph at `global.root` as the CLI's caller.
pub(crate) fn body_report(
    op: &'static OpSpec,
    body: Result<Value, GraphError>,
    global: Global<'_>,
) -> output::Report<Value> {
    match body {
        Ok(body) => report_on(op, body, global),
        Err(e) => output::Report::failed(e),
    }
}

/// [`run`] for a family that prints its own text: the request `matches`
/// gives runs through the handler the registry gives `op`, as every
/// interface runs it, and `print_data` gets its data decoded as `Data` in
/// text mode ([`emit_as`]). `--json` prints the envelope.
pub(crate) fn run_decoded<Data>(
    op: &'static OpSpec,
    matches: &ArgMatches,
    global: Global<'_>,
    print_data: impl FnOnce(&Data),
) -> u8
where
    Data: serde::de::DeserializeOwned + serde::Serialize,
{
    let json = global.json;
    let report = report(op, matches, global);
    emit_as(op, &op.cli.join("."), json, report, print_data)
}

/// [`run_decoded`] for an operation whose request the CLI checks itself
/// first: the request `matches` gives must decode as `Req`, as the
/// handler decodes it, before anything opens ([`checked_report`]).
pub(crate) fn run_as<Req, Data>(
    op: &'static OpSpec,
    matches: &ArgMatches,
    global: Global<'_>,
    print_data: impl FnOnce(&Data),
) -> u8
where
    Req: serde::de::DeserializeOwned,
    Data: serde::de::DeserializeOwned + serde::Serialize,
{
    let json = global.json;
    let report = checked_report::<Req>(op, matches, global);
    emit_as(op, &op.cli.join("."), json, report, print_data)
}

/// The report of the request `matches` gives, run as `op` through its
/// registry handler, unprinted: for a family whose output needs the
/// whole report before it prints.
pub(crate) fn report(
    op: &'static OpSpec,
    matches: &ArgMatches,
    global: Global<'_>,
) -> output::Report<Value> {
    match request(op, matches) {
        Ok(body) => report_on(op, body, global),
        Err(e) => output::Report::failed(e),
    }
}

/// [`report`], with the request checked as `Req` first: one that doesn't
/// decode as the handler decodes it is refused here, before the call opens
/// the graph or the store.
pub(crate) fn checked_report<Req: serde::de::DeserializeOwned>(
    op: &'static OpSpec,
    matches: &ArgMatches,
    global: Global<'_>,
) -> output::Report<Value> {
    checked_report_at::<Req>(op, matches, global, None)
}

/// [`checked_report`], run at the clock reading `now_ms` when the command
/// already took one ([`On::now_ms`]).
pub(crate) fn checked_report_at<Req: serde::de::DeserializeOwned>(
    op: &'static OpSpec,
    matches: &ArgMatches,
    global: Global<'_>,
    now_ms: Option<u64>,
) -> output::Report<Value> {
    match checked_request::<Req>(op, matches) {
        Ok(body) => {
            let actor = Some((global.actor_named, global.actor_override));
            let on = On {
                now_ms,
                ..cli_on(global)
            };
            call_with(op, body, on, actor)
        }
        Err(e) => output::Report::failed(e),
    }
}

/// Bind the CLI arguments and check them before opening or forwarding the call.
pub(crate) fn checked_request<Req: serde::de::DeserializeOwned>(
    op: &OpSpec,
    matches: &ArgMatches,
) -> Result<Value, GraphError> {
    let body = request(op, matches)?;
    decoded::<Req>(op, body.clone())?;
    Ok(body)
}

/// The request a family built from its own parsed arguments (one whose
/// CLI keeps compatibility flags the request table doesn't carry, or that
/// calls again with an answer it asked for), as the body its handler
/// decodes.
pub(crate) fn body_of(req: &impl serde::Serialize) -> Result<Value, GraphError> {
    serde_json::to_value(req).map_err(|e| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!("the request has no JSON form: {e}"),
        )
    })
}

/// A reply's data as `Data`, for a family that reads it before or while it
/// prints. A reply whose JSON doesn't decode as `Data` is a bug (its
/// handler and that type disagree): in every build, the report then fails
/// with `api.unsupported`, keeping its diagnostics, and its command exits
/// nonzero ([`undecoded`]).
pub(crate) fn typed<Data: serde::de::DeserializeOwned>(
    op: &OpSpec,
    r: output::Report<Value>,
) -> output::Report<Data> {
    match r.data.map(serde_json::from_value::<Data>).transpose() {
        Ok(data) => output::Report {
            data,
            diagnostics: r.diagnostics,
            failure: r.failure,
        },
        // A failed report's data needn't be `Data` (a lost write's outcome
        // isn't): it keeps its own failure, and the envelope printer keeps
        // that outcome ([`crate::remote::lost_outcome`]).
        Err(_) if r.failure.is_some() => output::Report {
            data: None,
            diagnostics: r.diagnostics,
            failure: r.failure,
        },
        Err(e) => {
            let e = undecoded(op, &e);
            let mut diagnostics = r.diagnostics;
            diagnostics.push(*e.diagnostic);
            output::Report {
                data: None,
                diagnostics,
                failure: Some(e.kind),
            }
        }
    }
}

/// Prints `report` as `command` does: `--json` prints its envelope as the
/// handler gave it, and text mode gives `print_data` its data decoded as
/// `Data` ([`typed`]), so a reply that doesn't decode fails the command
/// rather than printing anything.
pub(crate) fn emit_as<Data: serde::de::DeserializeOwned + serde::Serialize>(
    op: &OpSpec,
    command: &str,
    json: bool,
    report: output::Report<Value>,
    print_data: impl FnOnce(&Data),
) -> u8 {
    if json {
        output::emit(command, true, report, |_| {})
    } else {
        output::emit(command, false, typed(op, report), print_data)
    }
}

/// Why `op`'s reply doesn't decode as the type its family reads it as:
/// its handler and that type disagree, a bug.
fn undecoded(op: &OpSpec, e: &serde_json::Error) -> GraphError {
    GraphError::failure(
        Code::ApiUnsupported,
        format!("`{}`'s reply doesn't decode for the CLI: {e}", op.name),
    )
}

/// `body` run as `op` through its registry handler, on the graph at
/// `global.root` as the CLI's caller.
fn report_on(op: &'static OpSpec, body: Value, global: Global<'_>) -> output::Report<Value> {
    let actor = Some((global.actor_named, global.actor_override));
    call_with(op, body, cli_on(global), actor)
}

/// Where a CLI call runs: the graph at `global.root`, as the CLI's caller.
pub(crate) fn cli_on(global: Global<'_>) -> On<'_> {
    On {
        root: global.root,
        actor: global.actor,
        caller: global.caller,
        options: global.options,
        transport: Transport::Cli,
        idempotency_key: None,
        traceparent: mdkg_api::op::process_traceparent(),
        leases: Default::default(),
        cancel: None,
        now_ms: None,
        caller_unidentified: false,
    }
}

/// `body` decoded as `op`'s handler decodes its request.
fn decoded<Req: serde::de::DeserializeOwned>(op: &OpSpec, body: Value) -> Result<Req, GraphError> {
    serde_json::from_value::<Req>(body).map_err(|e| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "the request doesn't fit `{}`: {}",
                op.name,
                mdkg_api::op::misfit(&e)
            ),
        )
    })
}

/// What a stream's printer does with what its subscription gives: each
/// event, its notes (how it waits), and a refusal, before the first event
/// or in the middle of the stream. Each family prints its own.
pub(crate) trait Printer<E, R> {
    /// Writes one event; an error once stdout is gone, which ends the
    /// stream.
    fn event(&mut self, event: &E) -> std::io::Result<()>;
    /// Writes the subscription's notes, each once.
    fn notes(&mut self, notes: Vec<mdkg_api::Diagnostic>) -> std::io::Result<()>;
    /// Writes the refusal; the command's exit code.
    fn refused(&mut self, report: output::Report<R>) -> u8;
    /// The subscription opened, at `cursor`: a refusal after this is the
    /// stream's, not its start's.
    fn opened(&mut self, _cursor: Option<&str>) {}
    /// The stream failed after it opened, with the data its operation's
    /// refusal carries, as JSON (`data`); the command's exit code. By
    /// default, [`Printer::refused`] without the data.
    fn failed(&mut self, report: output::Report<()>, data: Option<serde_json::Value>) -> u8 {
        let _ = data;
        self.refused(output::Report {
            data: None,
            diagnostics: report.diagnostics,
            failure: report.failure,
        })
    }
    /// How long the stream may be idle (nothing written) before
    /// [`Printer::idle`]: by default the CLI's wake safety interval, so it
    /// asks whether stdout's reader is still there only at the doorbell's
    /// safety look, when the machine sets one; else it takes no timed wake
    /// and learns so at its next write. `None` takes no timed wake at all.
    fn idle_every(&self) -> Option<std::time::Duration> {
        Some(wake_safety_poll().unwrap_or(mdkg_api::sub::IDLE_WAIT))
    }
    /// The stream was idle for [`Printer::idle_every`], at `cursor`; an
    /// error ends it. By default, whether stdout's reader is gone.
    fn idle(&mut self, _cursor: Option<&str>) -> std::io::Result<()> {
        if stdout_closed() {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

/// A stream operation: the subscription its registry stream handler
/// opens on the request `matches` gives, decoded as `Req`
/// ([`mdkg_api::Call::stream_as`]), with each event given to `printer` as
/// it comes ([`run_stream_request`]).
pub(crate) fn run_stream<Req, E, R>(
    op: &'static OpSpec,
    matches: &ArgMatches,
    global: Global<'_>,
    printer: &mut dyn Printer<E, R>,
) -> u8
where
    Req: serde::de::DeserializeOwned + Send + 'static,
    E: 'static,
    R: 'static,
{
    run_stream_request(op, typed_request::<Req>(op, matches), global, printer)
}

/// [`run_stream`] on a request the command bound itself. It ends with the
/// stream, when its reader closes stdout, or on SIGINT or SIGTERM, which
/// stop the subscription: the signal also rings its doorbell, so an idle
/// stream wakes for it at once and asks no stop flag on a timer. A second
/// signal takes the default action, for a stream blocked writing to a
/// reader that stopped reading.
pub(crate) fn run_stream_request<Req, E, R>(
    op: &'static OpSpec,
    req: Result<Req, GraphError>,
    global: Global<'_>,
    printer: &mut dyn Printer<E, R>,
) -> u8
where
    Req: Send + 'static,
    E: 'static,
    R: 'static,
{
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let on = On {
        root: global.root,
        actor: global.actor,
        caller: global.caller,
        options: global.options,
        transport: Transport::Cli,
        idempotency_key: None,
        traceparent: mdkg_api::op::process_traceparent(),
        leases: Default::default(),
        cancel: Some(std::sync::Arc::clone(&cancel)),
        now_ms: None,
        caller_unidentified: false,
    };
    let actor = Some((global.actor_named, global.actor_override));
    let opening = crate::signals::cancel_while_opening(&cancel);
    let opened = match req.map_err(output::Report::failed) {
        Ok(req) => open_stream(op, req, on, actor),
        Err(report) => Err(report),
    };
    let (mut sub, notes) = match opened {
        Ok(opened) => opened,
        Err(report) => {
            let code = printer.refused(report);
            drop(opening);
            return code;
        }
    };
    // Register steady-state stream signal handlers BEFORE dropping the
    // pre-open guard so SIGINT/SIGTERM are never swallowed in the gap
    // (including while printing startup notes).
    crate::signals::stop_subscription(&sub.signal_stop());
    drop(opening);
    // In ref mode the command was bound to the graph cache, whose shared
    // lock would otherwise last as long as the stream and keep every graph
    // write (and a `status` that refreshes the cache) waiting. A stream
    // reads only what its subscription opened: its store, log or folder.
    crate::coord::graph_git::unbind();
    printer.opened(sub.cursor());
    if !notes.is_empty()
        && let Err(error) = printer.notes(notes)
    {
        return closed(&error);
    }
    let code = follow(&mut sub, printer);
    write_test_counts();
    code
}

/// The subscription `op`'s registry stream handler opens on `req`, for a
/// call framed by `on` ([`mdkg_api::Call::stream_as`]):
/// every interface's way into a stream. The call's graph binding, if it
/// made one, ends as the subscription opens: a stream reads only what its
/// subscription opened. With it come the notes its open had (a saved
/// replay state it passed over, say), for the caller to give out before
/// its first wait, which may be a long one: every interface's stream says
/// them at its start, not with its first event.
pub(crate) fn open_stream<Req, E, R>(
    op: &'static OpSpec,
    req: Req,
    on: On<'_>,
    actor: Option<(bool, bool)>,
) -> Result<(mdkg_api::sub::Subscription<E>, Vec<mdkg_api::Diagnostic>), output::Report<R>>
where
    Req: Send + 'static,
    E: 'static,
    R: 'static,
{
    // A routed checkout's transport answers once: no stream crosses it.
    if crate::remote::route_for(op).is_some() {
        return Err(output::Report::failed(crate::remote::stream_refused(
            op,
            on.actor.as_deref(),
        )));
    }
    let (call, _bound, _) = on_call(op, on, actor, false).map_err(output::Report::failed)?;
    let mut sub = call.stream_as(op.name, req).map_err(|r| output::Report {
        data: r.data,
        diagnostics: r.diagnostics,
        failure: r.failure,
    })?;
    let notes = sub.take_notes();
    Ok((sub, notes))
}

/// What [`follow`] reads: a subscription, or a test's stand-in.
trait Followed<E> {
    fn next(
        &mut self,
        until: std::time::Instant,
    ) -> Result<Option<mdkg_api::Item<E>>, mdkg_api::Report<()>>;
    fn cursor(&self) -> Option<&str>;
    fn take_notes(&mut self) -> Vec<mdkg_api::Diagnostic>;
    fn take_failure(&mut self) -> Option<serde_json::Value>;
}

impl<E: 'static> Followed<E> for mdkg_api::sub::Subscription<E> {
    fn next(
        &mut self,
        until: std::time::Instant,
    ) -> Result<Option<mdkg_api::Item<E>>, mdkg_api::Report<()>> {
        mdkg_api::sub::Subscription::next(self, until)
    }
    fn cursor(&self) -> Option<&str> {
        mdkg_api::sub::Subscription::cursor(self)
    }
    fn take_notes(&mut self) -> Vec<mdkg_api::Diagnostic> {
        mdkg_api::sub::Subscription::take_notes(self)
    }
    fn take_failure(&mut self) -> Option<serde_json::Value> {
        mdkg_api::sub::Subscription::take_failure(self)
    }
}

/// How far ahead a stream whose printer asks for no idle sets its
/// deadline: never reached, so it takes no timed look of its own (the
/// doorbell splits the wait into day-long receives no caller sees, and
/// the machine's safety poll, when set, is the subscription's own).
const NO_IDLE: std::time::Duration = std::time::Duration::from_secs(100 * 365 * 86_400);

/// [`run_stream_request`]'s loop: each event to `printer`, until the
/// stream ends, fails, or its reader goes. A printer with no
/// [`Printer::idle_every`] is never asked [`Printer::idle`].
fn follow<E, R>(sub: &mut dyn Followed<E>, printer: &mut dyn Printer<E, R>) -> u8
where
    E: 'static,
{
    let mut written = std::time::Instant::now();
    loop {
        let every = printer.idle_every();
        let until = every.map_or_else(
            || {
                let now = std::time::Instant::now();
                now.checked_add(NO_IDLE)
                    .unwrap_or(now + mdkg_api::sub::IDLE_WAIT)
            },
            |every| written + every,
        );
        let wrote = match sub.next(until) {
            Ok(Some(mdkg_api::Item::Event(event))) => {
                written = std::time::Instant::now();
                printer.event(&event)
            }
            Ok(Some(_)) if every.is_none() => Ok(()),
            Ok(Some(_)) => {
                written = std::time::Instant::now();
                printer.idle(sub.cursor())
            }
            Ok(None) => return 0,
            Err(r) => {
                let data = sub.take_failure();
                let mut diagnostics = r.diagnostics;
                diagnostics.extend(sub.take_notes());
                let report = output::Report {
                    data: None,
                    diagnostics,
                    failure: r.failure,
                };
                return printer.failed(report, data);
            }
        };
        if let Err(error) = wrote {
            return closed(&error);
        }
        let notes = sub.take_notes();
        if !notes.is_empty()
            && let Err(error) = printer.notes(notes)
        {
            return closed(&error);
        }
    }
}

/// The exit code of a stream whose write failed: 0 when its reader went
/// away (a broken pipe), else a failure's, said on stderr.
fn closed(error: &std::io::Error) -> u8 {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return 0;
    }
    eprintln!("error: the stream's output failed: {error}");
    mdkg_api::ErrorKind::Failure.exit_code()
}

/// A debug build's test hook: with `MDKG_TEST_WATCH_COUNTS=<file>`, a
/// stream that ends writes there how its waits ended (the doorbell's
/// counts), for the idle acceptance test. A release build never reads the
/// variable.
fn write_test_counts() {
    if !cfg!(debug_assertions) {
        return;
    }
    let Some(file) = std::env::var_os("MDKG_TEST_WATCH_COUNTS") else {
        return;
    };
    let health = mdkg_api::wake::health();
    let counts = serde_json::json!({
        "rings": health.rings,
        "safety_polls": health.safety_polls,
        "deadlines": health.deadlines,
        "stop_looks": health.stop_looks,
    });
    let _ = std::fs::write(file, counts.to_string());
}

/// Whether stdout's reader is gone (a closed pipe or socket, a hung-up
/// terminal), asked without writing: `poll` reports a hang-up (macOS) or
/// an error (Linux) on it. A file, or a reader still there, isn't closed.
/// `POLLNVAL` isn't asked: macOS answers it for a device such as
/// `/dev/null`, which is open; a stdout truly closed ends the stream at
/// its next write.
fn stdout_closed() -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let out = std::io::stdout();
    let mut fds = [PollFd::new(&out, PollFlags::OUT)];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    poll(&mut fds, Some(&now)).is_ok()
        && fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR)
}

/// Where a dispatched call runs, and for whom: what an interface's
/// framing gives the kernel besides the request.
#[derive(Debug)]
pub(crate) struct On<'a> {
    /// The graph's root ([`Kernel::open`]), or a folder ([`Kernel::at`]).
    pub(crate) root: &'a Path,
    /// Who acts: `--as`, MCP's actor, serve's `Mdkg-Actor`.
    pub(crate) actor: Option<String>,
    /// The process the call's turn checks judge.
    pub(crate) caller: Caller,
    pub(crate) options: OpenOptions,
    pub(crate) transport: Transport,
    /// serve's `Idempotency-Key`.
    pub(crate) idempotency_key: Option<String>,
    /// The W3C trace the call's records carry ([`Call::with_traceparent`]):
    /// the CLI's own, an MCP server's session's, and none of serve's,
    /// since a server's trace is no caller's.
    pub(crate) traceparent: Option<String>,
    /// Target admission captured by the interface, separate from transport.
    pub(crate) leases: mdkg_api::leases::inputs::Admission,
    /// The interface's cancel for a call that waits
    /// ([`mdkg_api::CallInputs::cancel`]): serve's when its client goes or
    /// it stops, MCP's when its client cancels the call.
    pub(crate) cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The CLI's clock reading for the call ([`mdkg_api::CallInputs::clock`]),
    /// when the command already took it: `status` prints its text at the
    /// reading the kernel answered at. None reads the clock at the call.
    pub(crate) now_ms: Option<u64>,
    /// The transport fact that the caller's process couldn't be
    /// identified ([`mdkg_api::CallInputs::caller_unidentified`]): serve's
    /// loopback listener, which has no peer pid.
    pub(crate) caller_unidentified: bool,
}

/// The kernel this process dispatches to: one, shared by every call and
/// thread, hosted by this program (its build, and its name as git runs
/// the node-file merge driver).
fn kernel() -> &'static Kernel {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    KERNEL.get_or_init(|| {
        let mut options = Options::default();
        options.build = crate::version::build();
        options.merge_driver = Some(mdkg_run::program::this_binary());
        // The CLI's own clock and lease length (`MDKG_NOW_MS`,
        // `MDKG_LEASE_TTL_MS`): the kernel reads no environment.
        options.clock = crate::coord::now_ms;
        options.lease_ttl_ms = crate::coord::ttl_ms();
        options.wake_safety_poll = wake_safety_poll();
        // This program's launcher checks an agent definition's section.
        options.launcher_definition = Some(mdkg_run::orchestration::agent::launcher_check);
        // And reads a committed one's section for the kernel's readers.
        options.launcher_read = Some(mdkg_run::orchestration::agent::launcher_read);
        options.doctor_checks = crate::doctor::host::CHECKS;
        options.doctor_version = Some(crate::version::LINE);
        options.doctor_environment = mdkg_api::doctor::DoctorEnvironment {
            path: std::env::var_os("PATH"),
            home: std::env::var_os("HOME").map(PathBuf::from),
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        };
        // And names its launcher's operations (a skill may name `install`),
        // which the kernel's registry runs beside its own.
        options.launcher_ops = launcher_ops();
        Kernel::new(options)
    })
}

/// The CLI's opt-in doorbell safety look, in milliseconds.
pub(crate) fn wake_safety_poll() -> Option<std::time::Duration> {
    static INTERVAL: OnceLock<Option<std::time::Duration>> = OnceLock::new();
    *INTERVAL.get_or_init(|| {
        std::env::var("MDKG_WAKE_SAFETY_MS")
            .ok()
            .as_deref()
            .and_then(parse_wake_safety_poll)
    })
}

fn parse_wake_safety_poll(value: &str) -> Option<std::time::Duration> {
    let ms = value.trim().parse::<u64>().ok().filter(|ms| *ms > 0)?;
    Some(std::time::Duration::from_millis(ms.max(10)))
}

/// The launcher's operations, which the kernel's registry runs beside its
/// own ([`mdkg_api::Options::launcher_ops`]).
#[cfg(not(test))]
fn launcher_ops() -> &'static [OpSpec] {
    mdkg_run::ops::OPS
}

/// The launcher's operations and the tests' own: a test's stand-in
/// handler runs only as a registered row of its own name, since a call
/// runs only the registry's rows.
#[cfg(test)]
fn launcher_ops() -> &'static [OpSpec] {
    &tests::LAUNCHER_OPS
}

/// Opens the graph for dispatch. The CLI can arrive with files already
/// bound by its entry gate. Other graph reads ask the kernel to bind
/// the cache for this call.
fn open_graph(
    op: &OpSpec,
    on: &On<'_>,
    inputs: &mdkg_api::CallInputs,
    non_writing: bool,
) -> Result<(Graph, Option<FilesLock>, Vec<mdkg_api::Diagnostic>), GraphError> {
    if let Some(mode) = cli_binding(on) {
        let graph = kernel().open_for(&mode.checkout, on.options, op, inputs)?;
        graph.bind_files(mode.root())?;
        return Ok((graph, None, Vec::new()));
    }
    let graph = kernel().open_for(on.root, on.options, op, inputs)?;
    // Only observing CLI status gets a bounded cache refresh. Projected
    // status keeps the snapshot opening and the normal report binding.
    if on.transport == Transport::Cli
        && op.name == "coordination.status"
        && op.store_opening == mdkg_ops::registry::StoreOpening::Checked
        && graph.mode() == mdkg_api::Mode::Ref
        && let Some(cache) = coord::graph_git::bind_status(on.root)?
    {
        graph.bind_files(&cache)?;
        return Ok((graph, None, Vec::new()));
    }
    let mut notices = Vec::new();
    let bound = if op.graph_files {
        if non_writing {
            graph.bind_call_files_non_writing(inputs, on.transport, &mut notices)
        } else {
            graph.bind_call_files(inputs, on.transport, &mut notices)
        }
    } else {
        Ok(None)
    };
    if on.transport == Transport::Cli {
        notices.drain(..).for_each(crate::output::notice);
    }
    Ok((graph, bound?, notices))
}

/// The binding the CLI made before it dispatched (`main`), when `on` names
/// it: by its cache, or, on the CLI, by its checkout, which `main`
/// dispatches a moved operation with. Binding again would resolve the
/// graph ref a second time, and could read a newer tip than the one the
/// command bound and refreshed (`status` defers a bound tip older than
/// its coordinator snapshot), and start git again.
fn cli_binding(on: &On<'_>) -> Option<std::sync::Arc<crate::coord::graph_git::RefMode>> {
    if let Some(mode) = crate::coord::graph_git::for_root(on.root) {
        return Some(mode);
    }
    if on.transport != Transport::Cli {
        return None;
    }
    let mode = crate::coord::graph_git::bound()?;
    let same = on.root == mode.checkout
        || std::fs::canonicalize(on.root)
            .ok()
            .zip(std::fs::canonicalize(&mode.checkout).ok())
            .is_some_and(|(a, b)| a == b);
    same.then_some(mode)
}

/// The one in-process run every interface shares: a call on the graph as
/// the caller, through its interface, and its report.
pub(crate) fn call(op: &'static OpSpec, body: Value, on: On<'_>) -> output::Report<Value> {
    call_with(op, body, on, None)
}

/// [`call`], with whether the CLI named the actor and overrode the
/// caller's. On a routed checkout (REACH1) the call runs on the far side
/// instead, over the route's transport, and nothing here opens a store.
pub(crate) fn call_with(
    op: &'static OpSpec,
    body: Value,
    on: On<'_>,
    actor_metadata: Option<(bool, bool)>,
) -> output::Report<Value> {
    if let Some(route) = crate::remote::route_for(op) {
        let how = mdkg_api::reach::Calling {
            actor: on.actor.as_deref(),
            actor_origin: actor_metadata
                .map(|(named, overridden)| mdkg_api::reach::ActorOrigin { named, overridden }),
            read_only: on.options.is_read_only(),
            interface: match on.transport {
                Transport::Mcp => mdkg_api::reach::Interface::Mcp,
                _ => mdkg_api::reach::Interface::Cli,
            },
            traceparent: on.traceparent.as_deref(),
        };
        return crate::remote::forward(route, op, body, &how);
    }
    if let Err(e) =
        mdkg_api::mail::sending::preflight_recipients(op.name, &body, on.actor.as_deref())
    {
        return output::Report::failed(e);
    }
    let non_writing = mdkg_api::kernel::request_is_non_writing(op.name, &body);
    // Observing status can recover a hot rollback journal. Like other
    // reports it leaves WAL recovery to a writer. Explicit read-only and
    // projected status keep the snapshot preflight.
    let mut opening = *op;
    if op.name == "coordination.status"
        && !on.options.is_read_only()
        && serde_json::from_value::<mdkg_api::leases::status::StatusRequest>(body.clone())
            .is_ok_and(|req| !req.no_observe)
    {
        opening.store_opening = mdkg_ops::registry::StoreOpening::Checked;
    }
    let opened = on_call(&opening, on, actor_metadata, non_writing);
    let ran = opened.map(|(call, _bound, bind_notices)| {
        let mut r = call.run(op.name, &Request { op: op.name, body });
        for n in bind_notices {
            if !r.diagnostics.contains(&n) {
                r.diagnostics.push(n);
            }
        }
        r
    });
    match ran {
        Ok(r) => output::Report {
            data: r.data,
            diagnostics: r.diagnostics,
            failure: r.failure,
        },
        Err(e) => output::Report::failed(e),
    }
}

/// The CLI's calls that pass their operation's handler a typed request
/// and keep its typed reply ([`mdkg_api::Call::run_as`]; root's rulings
/// on TYPEDDISPATCH, Q1 and Q2, and TYPEDPRIVATE (a)), since JSON can't
/// carry what they need:
/// - `msg send`: its `--text-file` and `--data-file` paths have no JSON
///   form;
/// - `holds`: its text's claim hint (`claim` on the reply) is the
///   kernel's translation of the scope, which the JSON leaves out;
/// - `msg list`: its text's paging word (`newest_first`) follows the
///   reader the kernel resolves, which the JSON leaves out;
/// - `msg decisions`: a `--message` id with a comma in it has no JSON
///   form (a request's id list splits at commas), and is refused whole;
/// - `install`: a `--binary` that isn't UTF-8 has no JSON form, and
///   install refuses it in its own order, or ignores it.
///
/// The registry picks the function, as for every interface. On a routed
/// checkout the request goes as its JSON form, and the reply comes back
/// decoded as `Data` ([`typed`]).
pub(crate) fn typed_call<Req, Data>(
    op: &'static OpSpec,
    req: Req,
    global: Global<'_>,
) -> output::Report<Data>
where
    Req: serde::Serialize + Send + 'static,
    Data: serde::de::DeserializeOwned + Send + 'static,
{
    if let Some(route) = crate::remote::route_for(op) {
        let trace = mdkg_api::op::process_traceparent();
        let how = mdkg_api::reach::Calling {
            actor: global.actor.as_deref(),
            actor_origin: Some(mdkg_api::reach::ActorOrigin {
                named: global.actor_named,
                overridden: global.actor_override,
            }),
            read_only: global.options.is_read_only(),
            interface: mdkg_api::reach::Interface::Cli,
            traceparent: trace.as_deref(),
        };
        let report = match body_of(&req) {
            Ok(body) => crate::remote::forward(route, op, body, &how),
            Err(e) => output::Report::failed(e),
        };
        return typed(op, report);
    }
    let actor = Some((global.actor_named, global.actor_override));
    let non_writing = body_of(&req)
        .ok()
        .is_some_and(|b| mdkg_api::kernel::request_is_non_writing(op.name, &b));
    let ran = on_call(op, cli_on(global), actor, non_writing)
        .map(|(call, _bound, _)| call.run_as(op.name, req));
    ran.map_or_else(output::Report::failed, output::Report::from)
}

/// The request `matches` gives, decoded as `op`'s handler decodes it, for
/// a [`typed_call`].
pub(crate) fn typed_request<Req: serde::de::DeserializeOwned>(
    op: &OpSpec,
    matches: &ArgMatches,
) -> Result<Req, GraphError> {
    request(op, matches).and_then(|body| decoded::<Req>(op, body))
}

/// Capture process inputs at the interface edge. A served request
/// discovers its own worktree, and never inherits a daemon's main-ref
/// override or trust pins; an MCP call keeps its server's trust pins.
fn on_call(
    op: &OpSpec,
    on: On<'_>,
    actor_metadata: Option<(bool, bool)>,
    non_writing: bool,
) -> Result<(mdkg_api::Call, Option<FilesLock>, Vec<mdkg_api::Diagnostic>), GraphError> {
    on_call_with_inputs(
        op,
        on,
        actor_metadata,
        mdkg_api::CallInputs::default(),
        non_writing,
    )
}

fn on_call_with_inputs(
    op: &OpSpec,
    on: On<'_>,
    actor_metadata: Option<(bool, bool)>,
    mut inputs: mdkg_api::CallInputs,
    non_writing: bool,
) -> Result<(mdkg_api::Call, Option<FilesLock>, Vec<mdkg_api::Diagnostic>), GraphError> {
    inputs.leases = on.leases;
    inputs.cancel = on.cancel.clone();
    inputs.caller_unidentified = on.caller_unidentified;
    let traceparent = on.traceparent.clone();
    inputs.env = crate::config_cmd::caller_env();
    // Only the lease-authority lookup falls back to the account's home;
    // the user settings read HOME as the caller set it.
    inputs.env.account_home = std::env::home_dir();
    // A session is the caller's, and a served request names none: never
    // the daemon's own `MDKG_SESSION` (LEASESESSION), nor a reach
    // transport's far process's (an unidentified caller's, whatever its
    // interface). The CLI and the MCP server are their session's own
    // processes, so they keep it.
    if matches!(on.transport, Transport::Http | Transport::Remote) || on.caller_unidentified {
        inputs.env.session = None;
    }
    if let Some((named, overridden)) = actor_metadata {
        inputs.actor_named = Some(named);
        inputs.actor_override = Some(overridden);
    }
    // The MCP server serves one worktree for the launcher that started it,
    // and that launcher's repository pins are its calls' trust, as they
    // were for the CLI children it used to run. Its main-ref override
    // stays its own. serve is shared, so its requests discover their own.
    if on.transport == Transport::Mcp {
        inputs.trust = mdkg_git::WorktreeTrust::current();
    }
    // Every graph commit made in process (a context pin, unpin, prune or
    // render, `config set`'s projection, a handover's checkpoint) takes its
    // identity from the caller's `GIT_COMMITTER_NAME` and `_EMAIL`, then its
    // Git config files, as `git` reads them ([`crate::coord::commit_config`]:
    // a `/dev/null` global names none),
    // and checks the graph branch's tracking in ref mode against the
    // caller's config files too, so an upstream set only in the global
    // file is seen. The CLI and the MCP server run as their caller (the
    // MCP server as the launcher that started it), so both fill them.
    // serve leaves them empty, keeping the daemon's own files out of a
    // request: it never routes those writes, and the ones it does commit
    // (a served `new` or `done`) go through `git`, as the daemon's own Git
    // configuration has its identity.
    if matches!(on.transport, Transport::Cli | Transport::Mcp) {
        inputs.git_commit_config = crate::coord::commit_config(&inputs.env);
        inputs.git_config_files = crate::coord::git_config_files();
    }
    if on.transport == Transport::Cli {
        crate::write::fault_inputs(&mut inputs);
        if op.cli == ["migrate"] {
            crate::migrate_cli::host_inputs(&mut inputs);
        }
        inputs.trust = mdkg_git::WorktreeTrust::current();
        inputs.main_ref = std::env::var(mdkg_git::MAIN_REF_ENV).ok();
        inputs.git_discovery_overridden = mdkg_git::process_discovery_overridden();
        inputs.config_unread = crate::graph_repair::config_unread().map(str::to_owned);
        inputs.no_actor_hint = NO_ACTOR_HINT.get().cloned();
        inputs.clock = Some(mdkg_ops::Clock {
            now_ms: on.now_ms.unwrap_or_else(crate::coord::now_ms),
            lease_ttl_ms: crate::coord::ttl_ms(),
        });
    }
    match op.scope {
        Scope::Graph => {
            let (graph, bound, bind_notices) = open_graph(op, &on, &inputs, non_writing)?;
            // Built right after the open: the call takes the open's store
            // check instead of checking the store again.
            inputs.after_open = true;
            let call = graph
                .call_via_with(
                    on.caller,
                    on.actor,
                    on.transport,
                    on.idempotency_key,
                    inputs,
                )?
                .with_traceparent(traceparent);
            Ok((call, bound, bind_notices))
        }
        Scope::Folder => {
            let folder = kernel().at_for(on.root, on.options, op)?;
            let call = folder
                .call_via_with(
                    on.caller,
                    on.actor,
                    on.transport,
                    on.idempotency_key,
                    inputs,
                )?
                .with_traceparent(traceparent);
            Ok((call, None, Vec::new()))
        }
    }
}

/// What a moved call answers MCP or serve: the envelope the CLI prints
/// with `--json`, and its report's diagnostics and failure.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) envelope: Value,
    pub(crate) diagnostics: Vec<mdkg_api::Diagnostic>,
    pub(crate) failure: Option<ErrorKind>,
}

/// [`call`], answered as MCP and serve answer, and as a host linking only
/// mdkg-api answers: with the kernel's envelope ([`mdkg_api::envelope::answer`]).
pub(crate) fn answer(op: &'static OpSpec, body: Value, on: On<'_>) -> Answer {
    answer_report(op, call(op, body, on))
}

/// Only session transitions need the actor's origin for abandonment.
/// Keep the existing lease and status semantics for other served calls.
pub(crate) fn answer_with_actor(
    op: &'static OpSpec,
    body: Value,
    on: On<'_>,
    actor_metadata: (bool, bool),
) -> Answer {
    let origin = (op.name == "session.transition").then_some(actor_metadata);
    answer_report(op, call_with(op, body, on, origin))
}

pub(crate) fn answer_peer(
    op: &'static OpSpec,
    body: Value,
    on: On<'_>,
    inputs: mdkg_api::CallInputs,
    warning: Option<mdkg_format::Diagnostic>,
) -> Answer {
    let actor = on.actor.as_deref().or(inputs.peer_mailbox.as_deref());
    let non_writing = mdkg_api::kernel::request_is_non_writing(op.name, &body);
    let mut report: output::Report<Value> =
        match mdkg_api::mail::sending::preflight_recipients(op.name, &body, actor) {
            Err(e) => output::Report::failed(e),
            Ok(()) => match on_call_with_inputs(op, on, None, inputs, non_writing) {
                Ok((call, _lock, bind_notices)) => {
                    let mut r: output::Report<Value> =
                        call.run(op.name, &Request { op: op.name, body }).into();
                    for n in bind_notices {
                        if !r.diagnostics.contains(&n) {
                            r.diagnostics.push(n);
                        }
                    }
                    r
                }
                Err(e) => output::Report::failed(e),
            },
        };
    report.diagnostics.extend(warning);
    answer_report(op, report)
}

fn answer_report(op: &'static OpSpec, report: output::Report<Value>) -> Answer {
    let diagnostics = report.diagnostics.clone();
    let failure = report.failure;
    let envelope = mdkg_api::envelope::answer(op, report.into());
    Answer {
        envelope,
        diagnostics,
        failure,
    }
}

/// A moved operation's data in text mode, until its family gives it a
/// printer of its own.
pub(crate) fn print(data: &Value) {
    println!("{}", serde_json::to_string_pretty(data).unwrap_or_default());
}

/// The operation's canonical CLI request from its declared arguments,
/// including internal arguments. HTTP derives the public subset from the
/// same table; global options remain inputs to the Call. A value a data
/// file would supply is carried by that family's interface edge.
pub(crate) fn request(op: &OpSpec, matches: &ArgMatches) -> Result<Value, GraphError> {
    let unparsed = || {
        GraphError::failure(
            Code::UsageInvalidArguments,
            format!("`{}` has no arguments table", op.cli.join(" ")),
        )
    };
    let mut m = matches;
    for word in op.cli {
        m = m.subcommand_matches(word).ok_or_else(unparsed)?;
    }
    let args = cli_request_args(op.cli).ok_or_else(unparsed)?;
    let given = |id: &str| matches!(m.value_source(id), Some(ValueSource::CommandLine));
    // The command's own arguments only: a global option is the call's,
    // and a group's id names no argument.
    let command = op
        .cli
        .iter()
        .try_fold(cli(), |c, word| c.find_subcommand(word))
        .ok_or_else(unparsed)?;
    // A parsed tree carries the global options in every command too
    // (`served::keep_cli`).
    let left_out = command
        .get_arguments()
        .filter(|a| !a.is_global_set())
        .map(|a| a.get_id().as_str())
        .find(|id| {
            *id != "json"
                && op.when.is_none_or(|w| w.arg != *id)
                && given(id)
                && !args.iter().any(|(a, _)| a == id)
        });
    if let Some(id) = left_out {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "`{id}` isn't carried to `{}` in this build",
                op.cli.join(" ")
            ),
        ));
    }
    let mut body = Map::new();
    for (id, arg) in args {
        if op.when.is_some_and(|when| when.arg == id) || !given(id) {
            continue;
        }
        let texts = || -> Result<Vec<Value>, GraphError> {
            m.get_raw(id)
                .into_iter()
                .flatten()
                .map(|v| text(id, v).map(Value::String))
                .collect()
        };
        let value = match arg {
            Arg::Text(_, flag) if is_text_file(arg) => text_file(id, flag, m)?,
            Arg::Flag(..) => Value::Bool(m.get_flag(id)),
            Arg::Positionals(_) | Arg::Repeated(..) | Arg::List(..) => Value::Array(texts()?),
            Arg::Data(..) => data(id, m)?,
            Arg::Positional(_) | Arg::Text(..) | Arg::Integer(..) | Arg::Count(..) => {
                texts()?.into_iter().next().unwrap_or(Value::Null)
            }
        };
        body.insert(arg.key().to_owned(), value);
    }
    Ok(Value::Object(body))
}

/// An argument's text: refused when it isn't Unicode, which no request
/// can carry.
fn text(id: &str, value: &OsStr) -> Result<String, GraphError> {
    value.to_str().map(str::to_owned).ok_or_else(|| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!("the value of `{id}` isn't Unicode"),
        )
    })
}

/// A data file's JSON (`-` is stdin): the value a request carries itself.
fn data(id: &str, m: &ArgMatches) -> Result<Value, GraphError> {
    let refused = |why: String| {
        GraphError::new(
            ErrorKind::Usage,
            mdkg_api::Diagnostic::error(Code::UsageInvalidArguments, why),
        )
    };
    let path = m
        .get_raw(id)
        .and_then(|mut v| v.next())
        .map(|v| text(id, v))
        .transpose()?
        .unwrap_or_default();
    let raw = if path == "-" {
        let mut raw = String::new();
        std::io::stdin()
            .read_to_string(&mut raw)
            .map_err(|e| refused(format!("stdin can't be read: {e}")))?;
        raw
    } else {
        std::fs::read_to_string(&path).map_err(|e| refused(format!("{path}: {e}")))?
    };
    serde_json::from_str(&raw).map_err(|e| refused(format!("{path} isn't JSON: {e}")))
}

/// A text file's text (`-` is stdin), which the request carries itself
/// ([`is_text_file`]). One that can't be read, or isn't UTF-8, is refused
/// with `io.read_failed` before the operation runs; the message names the
/// flag, never the path or the text.
fn text_file(id: &str, flag: &str, m: &ArgMatches) -> Result<Value, GraphError> {
    let path = m
        .get_raw(id)
        .and_then(|mut v| v.next())
        .map(|v| text(id, v))
        .transpose()?
        .unwrap_or_default();
    let read = if path == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map(|_| text)
    } else {
        std::fs::read_to_string(&path)
    };
    read.map(Value::String).map_err(|e| {
        let from = if path == "-" { "stdin" } else { "the file" };
        GraphError::new(
            ErrorKind::Usage,
            mdkg_api::Diagnostic::error(
                Code::IoReadFailed,
                format!("can't read {flag}'s text from {from}: {e}"),
            ),
        )
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clap::CommandFactory as _;
    use serde_json::json;

    #[test]
    fn wake_safety_poll_preserves_the_cli_opt_in_and_minimum() {
        use std::time::Duration;

        for value in ["", " 0 ", "-1", "later"] {
            assert_eq!(parse_wake_safety_poll(value), None);
        }
        assert_eq!(
            parse_wake_safety_poll(" 1 "),
            Some(Duration::from_millis(10))
        );
        assert_eq!(
            parse_wake_safety_poll("50"),
            Some(Duration::from_millis(50))
        );
    }

    /// A reply that doesn't decode as the type its family reads it as
    /// fails its command in every build, not only where debug assertions
    /// run: the report keeps what it said, fails
    /// with `api.unsupported` and a nonzero exit, and text mode prints
    /// none of it. One that decodes prints and exits 0.
    #[test]
    fn a_reply_that_doesnt_decode_fails_its_command_in_every_build() {
        #[derive(Debug, serde::Serialize, serde::Deserialize)]
        struct Wanted {
            needed: u64,
        }
        let op = mdkg_api::registry::find("coordination.status").expect("the op");
        let said = *GraphError::usage(Code::UsageInvalidArguments, "said before").diagnostic;
        let reply = |data: Value| output::Report {
            data: Some(data),
            diagnostics: vec![said.clone()],
            failure: None,
        };
        let r = typed::<Wanted>(op, reply(json!({"other": 1})));
        assert!(r.data.is_none());
        assert_ne!(r.exit_code(), 0);
        let codes: Vec<Code> = r.diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, [Code::UsageInvalidArguments, Code::ApiUnsupported]);
        let mut printed = false;
        let code = emit_as(
            op,
            "status",
            false,
            reply(json!({"other": 1})),
            |_: &Wanted| printed = true,
        );
        assert_ne!(code, 0);
        assert!(!printed, "nothing of an undecoded reply is printed");
        let code = emit_as(
            op,
            "status",
            false,
            reply(json!({"needed": 1})),
            |w: &Wanted| printed = w.needed == 1,
        );
        assert_eq!(code, 0);
        assert!(printed);
    }

    /// A follower whose printer asks for no idle (heartbeats off) waits
    /// with no deadline it would reach, and an idle item never reaches its
    /// printer.
    #[test]
    fn a_stream_with_no_idle_interval_never_asks_its_printer_idle() {
        struct Fake {
            untils: Vec<std::time::Instant>,
        }
        impl Followed<()> for Fake {
            fn next(
                &mut self,
                until: std::time::Instant,
            ) -> Result<Option<mdkg_api::Item<()>>, mdkg_api::Report<()>> {
                self.untils.push(until);
                // Two deadlines pass, then the stream stops.
                Ok((self.untils.len() < 3).then_some(mdkg_api::Item::Idle))
            }
            fn cursor(&self) -> Option<&str> {
                None
            }
            fn take_notes(&mut self) -> Vec<mdkg_api::Diagnostic> {
                Vec::new()
            }
            fn take_failure(&mut self) -> Option<serde_json::Value> {
                None
            }
        }
        struct Quiet {
            every: Option<std::time::Duration>,
            idles: usize,
        }
        impl Printer<(), ()> for Quiet {
            fn event(&mut self, _: &()) -> std::io::Result<()> {
                Ok(())
            }
            fn notes(&mut self, _: Vec<mdkg_api::Diagnostic>) -> std::io::Result<()> {
                Ok(())
            }
            fn refused(&mut self, _: output::Report<()>) -> u8 {
                1
            }
            fn idle_every(&self) -> Option<std::time::Duration> {
                self.every
            }
            fn idle(&mut self, _: Option<&str>) -> std::io::Result<()> {
                self.idles += 1;
                Ok(())
            }
        }
        let started = std::time::Instant::now();
        let mut fake = Fake { untils: Vec::new() };
        let mut off = Quiet {
            every: None,
            idles: 0,
        };
        assert_eq!(follow(&mut fake, &mut off), 0);
        assert_eq!(off.idles, 0, "no heartbeat asked for, none written");
        assert_eq!(fake.untils.len(), 3);
        assert!(
            fake.untils
                .iter()
                .all(|u| *u > started + mdkg_api::sub::IDLE_WAIT * 52),
            "no deadline within a year: no timed look"
        );
        // With an interval, each idle deadline reaches the printer.
        let mut fake = Fake { untils: Vec::new() };
        let mut on = Quiet {
            every: Some(std::time::Duration::from_secs(1)),
            idles: 0,
        };
        assert_eq!(follow(&mut fake, &mut on), 0);
        assert_eq!(on.idles, 2);
    }

    fn parsed(argv: &[&str]) -> ArgMatches {
        crate::Cli::command().try_get_matches_from(argv).unwrap()
    }

    /// The parsed arguments that select `op`: none for a plain row, and
    /// its command given the flag value it requires for a row with one.
    fn selecting(op: &OpSpec) -> ArgMatches {
        let Some(when) = op.when else {
            return ArgMatches::default();
        };
        let mut argv = vec!["mdkg".to_string()];
        argv.extend(op.cli.iter().map(|w| w.to_string()));
        // The selector names a clap argument ID. Resolve the public flag
        // from the command and add a value only if the option takes one.
        let command = op
            .cli
            .iter()
            .try_fold(cli(), |c, word| c.find_subcommand(word))
            .unwrap_or_else(|| panic!("{}: no command", op.name));
        let arg = command
            .get_arguments()
            .find(|a| a.get_id() == when.arg)
            .unwrap_or_else(|| panic!("{}: no argument {}", op.name, when.arg));
        let long = arg
            .get_long()
            .unwrap_or_else(|| panic!("{}: no long option for {}", op.name, when.arg));
        argv.push(format!("--{long}"));
        if arg.get_action().takes_values() {
            argv.push(when.value.to_string());
        }
        crate::Cli::command()
            .try_get_matches_from(&argv)
            .unwrap_or_else(|e| panic!("{}: {e}", op.name))
    }

    fn op(name: &str) -> &'static OpSpec {
        mdkg_api::find(name).unwrap()
    }

    /// The launcher's operations, then the tests' stand-ins, each a row of
    /// this binary's table under a name of its own (`test.<kind>:<name>`):
    /// `echo` answers with its request and actor, `named` with the row it
    /// ran for, and `read` and `read_marked` as [`reader`] says.
    pub(crate) static LAUNCHER_OPS: std::sync::LazyLock<&'static [OpSpec]> =
        std::sync::LazyLock::new(|| {
            let name = |kind: &str, op: &OpSpec| -> &'static str {
                Box::leak(format!("test.{kind}:{}", op.name).into_boxed_str())
            };
            let mut ops: Vec<OpSpec> = mdkg_run::ops::OPS.to_vec();
            for op in crate::registry::ops() {
                ops.push(OpSpec {
                    name: name("echo", op),
                    handler: Some(mdkg_api::op!(echo)),
                    stream: None,
                    ..*op
                });
                if op.handler.is_some() {
                    ops.push(OpSpec {
                        name: name("named", op),
                        handler: Some(mdkg_ops::Handler(named)),
                        ..*op
                    });
                }
                let read = OpSpec {
                    name: name("read", op),
                    handler: Some(mdkg_api::op!(read_work)),
                    stream: None,
                    graph_files: false,
                    needs_actor: true,
                    ..*op
                };
                ops.push(read);
                ops.push(OpSpec {
                    name: name("read_marked", op),
                    ..read.graph_files().no_actor()
                });
            }
            Box::leak(ops.into_boxed_slice())
        });

    /// The tests' registered stand-in `test.<kind>:<op's name>`.
    pub(crate) fn stand_in(kind: &str, op: &OpSpec) -> &'static OpSpec {
        let name = format!("test.{kind}:{}", op.name);
        LAUNCHER_OPS
            .iter()
            .find(|row| row.name == name)
            .expect("a registered stand-in")
    }

    /// `op` with a handler that answers with its request and actor, as a
    /// registered row ([`LAUNCHER_OPS`]).
    pub(crate) fn with_echo(op: &OpSpec) -> &'static [OpSpec] {
        std::slice::from_ref(stand_in("echo", op))
    }

    /// The handler of every `test.named:` row: it names the row it was
    /// called for, and lists an open review round naming `lane-a`.
    pub(crate) fn named(
        _: &mdkg_ops::Ctx,
        _: &dyn mdkg_api::GraphRef,
        r: &mdkg_api::Request,
    ) -> mdkg_api::Report {
        let round = json!({"kind": "review", "state": "open", "reviewers": ["lane-a"]});
        mdkg_api::Report::ok(json!({"op": r.op, "entries": [round]}))
    }

    fn echo(call: &mdkg_api::Call, req: &Value) -> mdkg_api::Report<Value> {
        mdkg_api::Report::ok(json!({
            "request": req,
            "actor": call.actor(),
            "transport": call.transport().as_str(),
            "key": call.idempotency_key(),
        }))
    }

    #[test]
    fn a_stream_ends_clean_when_its_reader_goes_and_fails_on_any_other_write_error() {
        assert_eq!(closed(&std::io::ErrorKind::BrokenPipe.into()), 0);
        let full = std::io::Error::other("no space left on device");
        assert_eq!(closed(&full), mdkg_api::ErrorKind::Failure.exit_code());
        assert_ne!(closed(&full), 0);
    }

    /// The CLI's upgrade rule reaches the kernel: standalone (the store's
    /// marker decides), `--allow-store-upgrade`'s allow, and the switch's
    /// hold each keep their cause.
    #[test]
    fn a_moved_command_opens_its_graph_under_the_cli_rule() {
        use mdkg_api::Upgrade;
        let open = OpenOptions::default();
        assert_eq!(
            options(Upgrade::Standalone, false),
            open.upgrade(Upgrade::Standalone)
        );
        assert_eq!(
            options(Upgrade::Allow, false),
            open.allow_store_upgrade(true)
        );
        assert_eq!(options(Upgrade::Refuse, false), open);
        assert_eq!(options(Upgrade::Refuse, true), open.read_only(true));
        // The host's switch keeps its cause, so the refusal names it.
        assert_eq!(options(Upgrade::Held, false), open.upgrade(Upgrade::Held));
        assert_ne!(options(Upgrade::Held, false), open);
    }

    #[test]
    fn a_command_runs_its_handler_only_once_its_family_moves() {
        let forward = op("msg.forward");
        let m = parsed(&["mdkg", "msg", "forward", "m-1", "--to", "lane-b"]);
        // Not moved (its row with no handler): the command falls through
        // to its arm.
        let unmoved: &'static [OpSpec] = Box::leak(Box::new([OpSpec {
            handler: None,
            ..*forward
        }]));
        assert_eq!(moved_in(unmoved, "msg.forward", &m), None);
        let ops = with_echo(forward);
        assert_eq!(moved_in(ops, "msg.forward", &m), Some(&ops[0]));
        assert_eq!(moved_in(ops, "msg.inbox", &m), None);
        assert_eq!(moved_in(ops, "msg", &m), None);
    }

    /// A row that requires a flag value is its command only with that
    /// value, and wins over the command's own row when given it.
    #[test]
    fn a_row_that_requires_a_flag_value_runs_only_with_it() {
        let row = |name, when: Option<mdkg_api::When>| OpSpec {
            name,
            cli: &["doctor"],
            handler: Some(mdkg_api::op!(echo)),
            when,
            ..*op("msg.inbox")
        };
        let store = row(
            "doctor.store",
            Some(mdkg_api::When {
                arg: "only",
                value: "store",
            }),
        );
        let only_store: &'static [OpSpec] = Box::leak(Box::new([store]));
        let with_flag = parsed(&["mdkg", "doctor", "--only", "store", "--json"]);
        let without = parsed(&["mdkg", "doctor", "--json"]);
        assert_eq!(
            moved_in(only_store, "doctor", &with_flag),
            Some(&only_store[0])
        );
        assert_eq!(moved_in(only_store, "doctor", &without), None);
        assert_eq!(request(&store, &with_flag).unwrap(), json!({}));
        let strict = parsed(&["mdkg", "doctor", "--only", "store", "--strict", "--json"]);
        assert_eq!(request(&store, &strict).unwrap(), json!({"strict": true}));
        // Beside the command's own row, in either order.
        let plain = row("doctor.all", None);
        for ops in [[store, plain], [plain, store]] {
            let ops: &'static [OpSpec] = Box::leak(Box::new(ops));
            let picked = |m| moved_in(ops, "doctor", m).map(|op| op.name);
            assert_eq!(picked(&with_flag), Some("doctor.store"));
            assert_eq!(picked(&without), Some("doctor.all"));
        }
    }

    #[test]
    fn the_doctor_registry_selects_default_store_and_repair() {
        for (flags, name) in [
            (&[][..], "doctor.all"),
            (&["--only", "store"][..], "doctor.store"),
            (&["--repair"][..], "doctor.repair"),
        ] {
            let mut argv = vec!["mdkg", "doctor", "--strict", "--json"];
            argv.extend_from_slice(flags);
            let matches = parsed(&argv);
            let selected = moved("doctor", &matches).unwrap();
            assert_eq!(selected.name, name);
            assert_eq!(
                request(selected, &matches).unwrap(),
                json!({"strict": true})
            );
        }
    }

    /// A stream row moves with its stream handler, and a follow flag picks
    /// the stream row of a command that also answers once.
    #[test]
    fn a_follow_flag_picks_its_commands_stream_row() {
        let picked = |argv: &[&str], name| moved(name, &parsed(argv)).map(|op| op.name);
        assert_eq!(
            picked(&["mdkg", "agents", "events", "--json"], "agents.events"),
            Some("agents.events")
        );
        assert_eq!(
            picked(
                &["mdkg", "agents", "events", "--follow", "--json"],
                "agents.events"
            ),
            Some("agents.events_follow")
        );
        assert_eq!(
            picked(&["mdkg", "agents", "logs", "rev"], "agents.logs"),
            Some("agents.logs")
        );
    }

    /// `words` parsed as a command line, with a placeholder (its first
    /// possible value, or `1`) for each argument it requires: those marked
    /// required, the first member of each required group, and any other
    /// that clap names as missing.
    fn parse(words: &[&str], command: &clap::Command) -> Result<crate::Cli, String> {
        use clap::Parser as _;
        use clap::error::{ContextKind, ContextValue, ErrorKind};
        let mut given: Vec<&clap::Arg> = command
            .get_arguments()
            .filter(|a| a.is_required_set())
            .collect();
        for group in command.get_groups().filter(|g| g.is_required_set()) {
            let first = group.get_args().next().expect("a group has members");
            given.extend(command.get_arguments().find(|a| a.get_id() == first));
        }
        // What a missing argument's usage (`--name <V>`, `<NAME>...`) names.
        let names = |a: &clap::Arg, usage: &str| match a.get_long() {
            Some(long) => usage.split(' ').next() == Some(&format!("--{long}")),
            None => {
                let shown = a
                    .get_value_names()
                    .and_then(|v| v.first())
                    .map(|v| v.to_string());
                let shown = shown.unwrap_or_else(|| a.get_id().as_str().to_uppercase());
                usage.trim_start_matches('<').split('>').next() == Some(shown.as_str())
            }
        };
        for _ in 0..8 {
            given.sort_by_key(|a| a.get_id().as_str());
            given.dedup_by_key(|a| a.get_id().as_str());
            let mut positionals: Vec<&&clap::Arg> =
                given.iter().filter(|a| a.is_positional()).collect();
            positionals.sort_by_key(|a| a.get_index());
            let mut argv: Vec<String> = std::iter::once("mdkg")
                .chain(words.iter().copied())
                .map(String::from)
                .collect();
            let value = |a: &clap::Arg| {
                let first = a
                    .get_possible_values()
                    .first()
                    .map(|v| v.get_name().to_string());
                first.unwrap_or_else(|| "1".into())
            };
            argv.extend(positionals.iter().map(|a| value(a)));
            for a in given.iter().filter(|a| !a.is_positional()) {
                argv.push(format!(
                    "--{}",
                    a.get_long().expect("an option has a long name")
                ));
                if a.get_action().takes_values() {
                    argv.push(value(a));
                }
            }
            let e = match crate::Cli::try_parse_from(&argv) {
                Ok(cli) => return Ok(cli),
                Err(e) if e.kind() == ErrorKind::MissingRequiredArgument => e,
                Err(e) => return Err(format!("`{}`: {e}", argv.join(" "))),
            };
            let missing = match e.get(ContextKind::InvalidArg) {
                Some(ContextValue::Strings(v)) => v.clone(),
                Some(ContextValue::String(v)) => vec![v.clone()],
                _ => Vec::new(),
            };
            let before = given.len();
            for usage in &missing {
                given.extend(
                    command.get_arguments().find(|a| {
                        names(a, usage) && !given.iter().any(|g| g.get_id() == a.get_id())
                    }),
                );
            }
            if given.len() == before {
                return Err(format!("`{}`: {e}", argv.join(" ")));
            }
        }
        Err("no command line found".into())
    }

    #[test]
    fn read_only_help_matches_eligibility() {
        use mdkg_api::store::{StoreError, store_error};
        use std::collections::BTreeSet;

        let refusal = store_error(StoreError::WritesForbidden);
        let hint = refusal.diagnostic.hint.as_deref().expect("read-only hint");
        assert!(hint.contains("--help"), "{hint}");
        let cli = crate::Cli::command();
        let help = cli
            .get_arguments()
            .find(|a| a.get_long() == Some("read-only"))
            .and_then(|a| a.get_long_help())
            .expect("read-only help")
            .to_string();
        let (_, list) = help.split_once("Eligible commands are ").unwrap();
        let (list, _) = list.split_once("Other commands").unwrap();
        let listed: BTreeSet<_> = list
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect();
        let mut eligible = BTreeSet::new();
        // The launcher and the deprecated channel alias have no registry rows.
        let paths = crate::registry::ops()
            .iter()
            .map(|op| op.cli)
            .chain([&["agents", "up"][..], &["room", "list"]]);
        for path in paths {
            let command = path.iter().fold(&cli, |c, word| {
                c.find_subcommand(*word).expect("registered command")
            });
            let name = path.join(" ");
            let allowed = |args: &[&str]| {
                let parsed = parse(&[path, args].concat(), command).unwrap();
                read_only_allowed(&parsed.command)
            };
            let plain = allowed(&[]);
            if plain {
                eligible.insert(name.clone());
            }
            let (flags, args): (&str, &[&str]) = match name.as_str() {
                "holds" => ("--actor", &["--actor", "worker"]),
                "agents up" => ("--dry-run", &["worker", "--once", "--dry-run"]),
                "handover" | "main wave" | "graph migrate-ref" => ("--dry-run", &["--dry-run"]),
                "msg watch" => {
                    assert!(!allowed(&["--idle-wal", "refuse", "--json"]));
                    ("--idle-wal wait", &["--idle-wal", "wait", "--json"])
                }
                "agents events" => {
                    assert!(plain && allowed(&["--wait", "0"]));
                    assert!(!allowed(&["--wait", "1"]));
                    assert!(!allowed(&["--follow"]));
                    continue;
                }
                "verify" => {
                    assert!(plain && !allowed(&["bundle.jsonl"]));
                    continue;
                }
                _ => continue,
            };
            assert!(!plain, "{name} requires {flags}");
            assert!(allowed(args), "{name} {args:?}");
            eligible.insert(format!("{name} {flags}"));
        }
        assert_eq!(listed, eligible);
    }

    /// R2, the CLI's half: every operation's command words are a command
    /// of this CLI whose parsed `Command::name` (what `main` dispatches
    /// on) resolves to that operation, with its own handler, once it has
    /// one (and to nothing before, so the command keeps its arm). Checked
    /// over the real table, and over it with every operation moved.
    #[test]
    fn every_command_resolves_to_its_own_operation_s_handler() {
        let cli = crate::Cli::command();
        let mut wrong = Vec::new();
        for op in crate::registry::ops() {
            let mut command = &cli;
            for word in op.cli {
                command = command
                    .find_subcommand(word)
                    .unwrap_or_else(|| panic!("{}: no command `{}`", op.name, op.cli.join(" ")));
            }
            let name = match parse(op.cli, command) {
                Ok(parsed) => parsed.command.name().to_string(),
                Err(e) => {
                    wrong.push(format!("{}: doesn't parse: {e}", op.name));
                    continue;
                }
            };
            if name != op.cli.join(".") {
                wrong.push(format!(
                    "{}: `{}` is named {name}",
                    op.name,
                    op.cli.join(" ")
                ));
            }
            assert_eq!(
                moved(&name, &selecting(op)).is_some(),
                op.handler.is_some() || op.stream.is_some(),
                "{}",
                op.name
            );
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        let all: &'static [OpSpec] = Box::leak(
            crate::registry::ops()
                .iter()
                .map(|op| OpSpec {
                    handler: Some(mdkg_api::op!(echo)),
                    ..*op
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        for op in all {
            let found = moved_in(all, &op.cli.join("."), &selecting(op)).expect("moved");
            assert_eq!(found.name, op.name);
            assert_eq!(found.handler, op.handler);
        }
    }

    /// `room <verb>` is the older name of `channel <verb>`: it routes to
    /// the same operation, so every check by operation (a report's
    /// binding, a stream's signals) treats the two alike (B2 R2 F5).
    #[test]
    fn a_room_command_routes_as_its_channel_operation() {
        let cli = crate::Cli::command();
        let mut seen = 0;
        for op in crate::registry::ops()
            .iter()
            .filter(|op| op.cli.first() == Some(&"channel"))
        {
            let mut words = vec!["room"];
            words.extend(&op.cli[1..]);
            let mut command = &cli;
            for word in &words {
                command = command
                    .find_subcommand(word)
                    .unwrap_or_else(|| panic!("no command `{}`", words.join(" ")));
            }
            let parsed = parse(&words, command).unwrap_or_else(|e| panic!("{e}"));
            assert!(matches!(parsed.command, Command::Room(_)), "{}", op.name);
            assert_eq!(route(&parsed.command), op.cli.join("."), "{}", op.name);
            let m = ArgMatches::default();
            assert_eq!(
                moved(route(&parsed.command), &m).map(|o| o.name),
                moved(&op.cli.join("."), &m).map(|o| o.name),
                "{}",
                op.name
            );
            assert_eq!(
                reports(&parsed.command, &m),
                mdkg_api::kernel::reports(op),
                "{}",
                op.name
            );
            seen += 1;
        }
        assert!(seen >= 4, "the channel verbs: {seen}");
    }

    #[test]
    fn a_parsed_command_gives_the_request_serve_takes() {
        let m = parsed(&[
            "mdkg",
            "msg",
            "inbox",
            "--json",
            "--all",
            "--mark-shown",
            "1/d/a,2/d/b",
        ]);
        let body = request(op("msg.inbox"), &m).unwrap();
        // Only what was given, by serve's keys; never --json.
        assert_eq!(body, json!({"all": true, "mark_shown": ["1/d/a", "2/d/b"]}));
        let keys = crate::ops_exec::served::request_args(&["msg", "inbox"]).unwrap();
        for key in body.as_object().unwrap().keys() {
            assert!(keys.iter().any(|(_, a)| a.key() == key), "{key}");
        }
    }

    /// A graph's root in a temp folder: a git checkout holding
    /// `.mdkg/config.json`.
    pub(crate) fn graph(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-dispatch-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(dir.join(".mdkg/config.json"), "{}\n").unwrap();
        crate::test_git::init(&dir, "main");
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn a_moved_call_answers_the_envelope_its_cli_call_prints() {
        let root = graph("answer");
        let inbox = &with_echo(op("msg.inbox"))[0];
        let on = |root| On {
            root,
            actor: Some("lane-a".into()),
            caller: Caller::this_process(),
            options: OpenOptions::default(),
            transport: Transport::Http,
            idempotency_key: Some("k-1".into()),
            traceparent: None,
            leases: Default::default(),
            cancel: None,
            now_ms: None,
            caller_unidentified: false,
        };
        // The interface's own request, as it bound it: no argv between.
        let ran = answer(inbox, json!({"mailbox": "lane-a", "all": true}), on(&root));
        assert_eq!(ran.failure, None);
        assert_eq!(
            ran.envelope,
            json!({
                "schema": "mdkg.msg.inbox.v1",
                "ok": true,
                "data": {
                    "request": {"mailbox": "lane-a", "all": true},
                    "actor": "lane-a",
                    "transport": "http",
                    "key": "k-1",
                },
                "diagnostics": [],
            })
        );
        // Not a graph's root: refused before anything runs, as an envelope.
        let inner = root.join(".mdkg");
        let refused = answer(inbox, json!({}), on(&inner));
        assert_eq!(refused.failure, Some(ErrorKind::Usage));
        assert_eq!(refused.envelope["ok"], false);
        assert_eq!(refused.envelope["schema"], "mdkg.msg.inbox.v1");
        assert_eq!(refused.envelope["diagnostics"][0]["code"], "config.missing");
        assert_eq!(refused.diagnostics[0].code, Code::ConfigMissing);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A graph folder no git repository holds, as `init` makes one there,
    /// runs a moved call as every interface dispatches it; a folder below a
    /// checkout's top is still refused.
    #[test]
    fn a_moved_call_runs_on_a_graph_no_repository_holds() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-dispatch-nogit-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(dir.join(".mdkg/config.json"), "{}\n").unwrap();
        let root = std::fs::canonicalize(&dir).unwrap();
        let inbox = &with_echo(op("msg.inbox"))[0];
        let on = |root| On {
            root,
            actor: Some("lane-a".into()),
            caller: Caller::this_process(),
            options: OpenOptions::default(),
            transport: Transport::Mcp,
            idempotency_key: None,
            traceparent: None,
            leases: Default::default(),
            cancel: None,
            now_ms: None,
            caller_unidentified: false,
        };
        let ran = answer(inbox, json!({"all": true}), on(&root));
        assert_eq!(ran.failure, None, "{:?}", ran.diagnostics);
        assert_eq!(ran.envelope["data"]["request"], json!({"all": true}));
        assert!(!root.join(".git").exists(), "nothing made a repository");
        // The same config below a checkout's top opens as its own graph,
        // on the checkout's store.
        let checkout = graph("nogit-below");
        let sub = checkout.join("sub");
        std::fs::create_dir_all(sub.join(".mdkg")).unwrap();
        std::fs::write(sub.join(".mdkg/config.json"), "{}\n").unwrap();
        let nested = answer(inbox, json!({}), on(&sub));
        assert_eq!(nested.failure, None, "{:?}", nested.diagnostics);
        assert_eq!(nested.envelope["data"]["request"], json!({}));
        // A folder below the top with no graph is still refused.
        let bare = checkout.join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        let refused = answer(inbox, json!({}), on(&bare));
        assert_eq!(refused.diagnostics[0].code, Code::ConfigMissing);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&checkout).unwrap();
    }

    /// `op` as a graph read: its handler answers the actor it ran as, the
    /// folder it read the graph from, and the work files there. Marked as
    /// the registry marks one (`graph_files`, needing no actor) when
    /// `marked`.
    fn reader(op: &OpSpec, marked: bool) -> &'static OpSpec {
        stand_in(if marked { "read_marked" } else { "read" }, op)
    }

    fn read_work(call: &mdkg_api::Call, _: &Value) -> mdkg_api::Report<Value> {
        let files = match call.files() {
            Ok(files) => files,
            Err(e) => return mdkg_api::Report::refused(e.kind, *e.diagnostic),
        };
        let mut work: Vec<String> = std::fs::read_dir(files.join(".mdkg/work"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        work.sort();
        mdkg_api::Report::ok(json!({
            "actor": call.actor(),
            "files": files,
            "work": work,
        }))
    }

    /// R1: in graph-ref mode a graph read reads the graph ref's files
    /// through every interface, with no actor named (R2): the CLI's from
    /// the cache `main` bound, MCP's and serve's from their checkout, bound
    /// for the call and ended with it. The checkout holds no graph.
    #[test]
    fn a_graph_read_in_ref_mode_reads_the_graph_ref_through_every_interface() {
        use crate::coord::graph_git::{self, tests::Clone, tests::TASK};
        let clone = Clone::new();
        assert!(!clone.dir.join(".mdkg").exists());
        let read = reader(op("node.list"), true);
        let on = |root, transport| On {
            root,
            actor: None,
            caller: Caller {
                actor: None,
                ..Caller::this_process()
            },
            options: OpenOptions::default(),
            transport,
            idempotency_key: None,
            traceparent: None,
            leases: Default::default(),
            cancel: None,
            now_ms: None,
            caller_unidentified: false,
        };
        let want = |ran: &Answer| {
            assert_eq!(ran.failure, None, "{:?}", ran.diagnostics);
            let data = &ran.envelope["data"];
            assert_eq!(data["actor"], Value::Null);
            assert_eq!(data["work"], json!([format!("{TASK}.md")]));
            data["files"].as_str().map(std::path::PathBuf::from)
        };
        for transport in [Transport::Mcp, Transport::Http] {
            let before = mdkg_git::git_runs();
            let ran = answer(read, json!({}), on(&clone.dir, transport));
            let files = want(&ran);
            assert_eq!(mdkg_git::git_runs(), before, "{transport:?}");
            // An uncached read uses a private copy for this call alone.
            assert!(!files.expect("bound tip").exists(), "{transport:?}");
            assert!(!clone.dir.join(".git/mdkg/graph/cache").exists());
            assert!(
                graph_git::bound().is_none(),
                "{transport:?}: the call's binding ended with it"
            );
        }
        // The CLI binds before it dispatches, and its root is the cache.
        let bound = graph_git::bind(&clone.dir).unwrap().unwrap();
        let ran = answer(read, json!({}), on(&bound, Transport::Cli));
        assert_eq!(want(&ran), Some(std::fs::canonicalize(&bound).unwrap()));
        assert!(graph_git::bound().is_some(), "the CLI's binding is its own");
        graph_git::unbind();
        // An operation not marked as reading the graph's files binds
        // nothing, and its read is refused, never served from the checkout.
        let plain = reader(op("node.list"), false);
        let refused = answer(
            plain,
            json!({}),
            On {
                actor: Some("lane-a".into()),
                ..on(&clone.dir, Transport::Mcp)
            },
        );
        assert_eq!(refused.diagnostics[0].code, Code::ConfigMissing);
        assert!(graph_git::bound().is_none());
        // One that needs an actor refuses a call that names none.
        let refused = answer(plain, json!({}), on(&clone.dir, Transport::Http));
        assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);
    }

    /// The binding carries settlement and node-key context to real lease
    /// computations as well as the files a graph reader asks for.
    #[test]
    fn a_current_ref_binding_supplies_lease_context_without_another_git_start() {
        use crate::coord::graph_git::{self, tests::Clone, tests::TASK};
        let clone = Clone::new();
        graph_git::bind(&clone.dir).unwrap().unwrap();
        graph_git::unbind();
        let claim = op("lease.claim");
        let holds = op("lease.holds");
        let on = |transport| On {
            root: &clone.dir,
            actor: Some("lane-a".into()),
            caller: Caller::this_process(),
            options: OpenOptions::default(),
            transport,
            idempotency_key: None,
            traceparent: None,
            leases: Default::default(),
            cancel: None,
            now_ms: None,
            caller_unidentified: false,
        };
        let before = mdkg_git::git_runs();
        let scope = format!(".mdkg/work/{TASK}.md");
        for transport in [Transport::Mcp, Transport::Http, Transport::Library] {
            let claimed = answer(claim, json!({"target": TASK}), on(transport));
            assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
            assert_eq!(claimed.envelope["data"]["lease"]["scope"], scope);
            let held = answer(holds, json!({"scope": scope, "node": TASK}), on(transport));
            assert_eq!(held.failure, None, "{:?}", held.diagnostics);
            assert_eq!(held.envelope["data"]["holds"], true);
            let asked = answer(
                op("lease.request"),
                json!({"target": TASK, "reason": "one fixture change"}),
                On {
                    actor: Some("lane-b".into()),
                    ..on(transport)
                },
            );
            assert_eq!(asked.failure, None, "{:?}", asked.diagnostics);
            let request = &asked.envelope["data"]["requests"][0];
            assert_eq!(
                request["lease"]["id"],
                claimed.envelope["data"]["lease"]["id"]
            );
            assert_eq!(request["sent"]["message"]["to"], json!(["lane-a"]));
            assert_eq!(request["sent"]["message"]["kind"], "question");
            let renewed = answer(op("lease.renew"), json!({}), on(transport));
            assert_eq!(renewed.failure, None, "{:?}", renewed.diagnostics);
            assert_eq!(renewed.envelope["data"]["renewed"][0]["scope"], scope);
            let updated = answer(
                op("node.update"),
                json!({"target": TASK, "status": "review"}),
                on(transport),
            );
            assert_eq!(updated.failure, None, "{:?}", updated.diagnostics);
            assert_eq!(updated.envelope["data"]["status"], "review");
            let cleared = answer(
                op("node.update"),
                json!({"target": TASK, "clear": true}),
                on(transport),
            );
            assert_eq!(cleared.failure, None, "{:?}", cleared.diagnostics);
            assert_eq!(cleared.envelope["data"]["status"], "progress");
            let snapshot = answer(
                op("coordination.status"),
                json!({"no_observe": true}),
                on(transport),
            );
            assert_eq!(snapshot.failure, None, "{:?}", snapshot.diagnostics);
            assert_eq!(snapshot.envelope["data"]["main"], "refs/heads/mdkg-graph");
            assert_eq!(snapshot.envelope["data"]["leases"][0]["scope"], scope);
            let released = answer(op("lease.release"), json!({"target": TASK}), on(transport));
            assert_eq!(released.failure, None, "{:?}", released.diagnostics);
            assert_eq!(released.envelope["data"]["lease"]["scope"], scope);
            assert!(graph_git::bound().is_none());
        }
        assert_eq!(
            mdkg_git::git_runs(),
            before,
            "the bound lease path starts no git"
        );
        let lock = mdkg_graph::refwrite::GraphLock::try_exclusive(
            &clone.dir.join(".git"),
            mdkg_graph::refwrite::LockMode::Local,
        )
        .unwrap();
        assert!(lock.is_some(), "the binding's lock ended with its call");
        drop(lock);
        // A read of the graph's files under the lease row's admission,
        // not marked as reading them, is refused (a kernel handler runs
        // only under its own row, so the stand-in is the tests' reader).
        let unbound = stand_in("read", holds);
        let refused = answer(
            unbound,
            json!({"scope": scope, "node": TASK}),
            on(Transport::Mcp),
        );
        assert_eq!(refused.diagnostics[0].code, Code::ConfigMissing);
    }

    /// A long-lived server reads a current cache without starting git.
    /// A binding that fails tells MCP and serve only its code.
    #[test]
    fn a_ref_mode_read_on_a_current_cache_starts_no_git() {
        use crate::coord::graph_git::{self, tests::Clone, tests::TASK};
        let clone = Clone::new();
        let read = reader(op("node.list"), true);
        let on = |transport| On {
            root: &clone.dir,
            actor: None,
            caller: Caller {
                actor: None,
                ..Caller::this_process()
            },
            options: OpenOptions::default(),
            transport,
            idempotency_key: None,
            traceparent: None,
            leases: Default::default(),
            cancel: None,
            now_ms: None,
            caller_unidentified: false,
        };
        let cache = || std::fs::canonicalize(clone.dir.join(".git/mdkg/graph/cache")).ok();
        let works = |ran: &Answer| {
            assert_eq!(ran.failure, None, "{:?}", ran.diagnostics);
            assert_eq!(ran.envelope["data"]["work"], json!([format!("{TASK}.md")]));
            let files = ran.envelope["data"]["files"].as_str();
            assert_eq!(files.map(std::path::PathBuf::from), cache());
        };
        // A cold report reads the tip. Status warms the cache for subsequent calls.
        let before = mdkg_git::git_runs();
        let cold = answer(read, json!({}), on(Transport::Mcp));
        assert_eq!(cold.failure, None, "{:?}", cold.diagnostics);
        assert_eq!(cold.envelope["data"]["work"], json!([format!("{TASK}.md")]));
        assert!(cache().is_none());
        graph_git::bind_status(&clone.dir)
            .expect("status")
            .expect("ref mode");
        graph_git::unbind();
        assert!(cache().is_some());
        assert_eq!(mdkg_git::git_runs(), before, "cold read and cache refresh");
        for transport in [Transport::Mcp, Transport::Http, Transport::Mcp] {
            works(&answer(read, json!({}), on(transport)));
            assert!(graph_git::bound().is_none(), "{transport:?}");
        }
        assert_eq!(
            mdkg_git::git_runs(),
            before,
            "a current cache's reads start no git"
        );
        // The lock is the call's: a writer can take it between calls.
        let common = clone.dir.join(".git");
        let lock = mdkg_graph::refwrite::GraphLock::try_exclusive(
            &common,
            mdkg_graph::refwrite::LockMode::Local,
        );
        assert!(lock.unwrap().is_some(), "no read holds the graph lock");
        // Anything the fast path can't vouch for goes to the full binding;
        // here it fails, and a remote caller gets only its code.
        let set = std::process::Command::new("git")
            .arg("-C")
            .arg(&clone.dir)
            .args(["config", "mdkg.graph.migrating", "2"])
            .status()
            .unwrap();
        assert!(set.success());
        for transport in [Transport::Mcp, Transport::Http] {
            let refused = answer(read, json!({}), on(transport));
            let d = &refused.diagnostics[0];
            assert_eq!(d.code.as_str(), "graph.migrating", "{transport:?}");
            assert_eq!(d.message, "the graph ref couldn't be bound for this read");
            assert!(!d.hint.as_deref().unwrap_or("").contains("install"));
        }
    }

    /// R2 outside git: a read that needs no actor runs with none in a
    /// graph folder no repository holds; one that needs an actor refuses.
    #[test]
    fn a_read_that_needs_no_actor_runs_with_none_outside_git() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-dispatch-noactor-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
        std::fs::write(dir.join(".mdkg/config.json"), "{}\n").unwrap();
        std::fs::write(dir.join(".mdkg/work/a.md"), "").unwrap();
        let root = std::fs::canonicalize(&dir).unwrap();
        let on = || On {
            root: &root,
            actor: None,
            caller: Caller {
                actor: None,
                ..Caller::this_process()
            },
            options: OpenOptions::default(),
            transport: Transport::Cli,
            idempotency_key: None,
            traceparent: None,
            leases: Default::default(),
            cancel: None,
            now_ms: None,
            caller_unidentified: false,
        };
        let ran = answer(reader(op("node.list"), true), json!({}), on());
        assert_eq!(ran.failure, None, "{:?}", ran.diagnostics);
        assert_eq!(ran.envelope["data"]["work"], json!(["a.md"]));
        assert_eq!(ran.envelope["data"]["files"], json!(root));
        let refused = answer(reader(op("node.list"), false), json!({}), on());
        assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn declared_hidden_arguments_are_bound_and_global_options_are_not() {
        let m = parsed(&[
            "mdkg",
            "claim",
            "src/a.rs",
            "src/b.rs",
            "--mode",
            "exclusive",
            "--branch",
            "topic",
            "--json",
        ]);
        assert_eq!(
            request(op("lease.claim"), &m).unwrap(),
            json!({
                "target": "src/a.rs", "more": ["src/b.rs"], "mode": "exclusive", "branch": "topic"
            })
        );
        let m = parsed(&["mdkg", "renew", "--local-turn", "run:lane-a", "--json"]);
        assert_eq!(
            request(op("lease.renew"), &m).unwrap(),
            json!({"local_turn": "run:lane-a"})
        );
        let served = crate::ops_exec::served::request_args(&["claim"]).unwrap();
        assert!(
            served
                .iter()
                .all(|(_, arg)| !matches!(arg.key(), "more" | "mode" | "branch"))
        );
        let m = parsed(&["mdkg", "--root=/r", "--as=a", "msg", "inbox", "--json"]);
        assert_eq!(request(op("msg.inbox"), &m).unwrap(), json!({}));
    }

    /// `new --body-file` is a text file: the CLI reads it, and the
    /// request (as MCP and HTTP give it) carries the text as `body`.
    #[test]
    fn a_body_file_s_text_is_the_request_s_body() {
        let served = crate::ops_exec::served::request_args(&["new"]).unwrap();
        let (_, body) = served
            .iter()
            .find(|(id, _)| *id == "body_file")
            .expect("--body-file is served");
        assert_eq!(*body, Arg::Text("body", "--body-file"));
        assert!(is_text_file(*body));
        assert!(!is_text_file(Arg::Text("request_id", "--request-id")));
        assert!(!is_text_file(Arg::Data("data", "--data-file")));

        let file = std::env::temp_dir().join(format!("mdkg-body-{}.md", std::process::id()));
        std::fs::write(&file, "# Overview\n\nMine.\n").unwrap();
        let path = file.to_str().unwrap();
        let m = parsed(&["mdkg", "new", "task", "A", "--body-file", path]);
        let body = request(op("node.new"), &m);
        std::fs::remove_file(&file).ok();
        assert_eq!(body.unwrap()["body"], "# Overview\n\nMine.\n");
        let m = parsed(&[
            "mdkg",
            "new",
            "task",
            "A",
            "--body-file",
            "/no/such/body.md",
        ]);
        let refused = request(op("node.new"), &m).unwrap_err();
        assert_eq!(refused.diagnostic.code, Code::IoReadFailed);
        assert!(!refused.diagnostic.message.contains("/no/such"));
    }

    #[test]
    fn a_moved_command_runs_through_a_call_on_its_graph() {
        let root = graph("run");
        let ops = with_echo(op("msg.inbox"));
        let global = |options| Global {
            root: &root,
            actor: Some("lane-a".into()),
            actor_named: true,
            actor_override: false,
            caller: Caller::this_process(),
            json: true,
            options,
        };
        let m = parsed(&["mdkg", "msg", "inbox", "--json", "--all"]);
        assert_eq!(run(&ops[0], &m, global(OpenOptions::default())), 0);
        // Not a graph root: the open is refused, and nothing ran.
        let inner = root.join(".mdkg");
        let refused = Global {
            root: &inner,
            ..global(OpenOptions::default())
        };
        assert_eq!(run(&ops[0], &m, refused), ErrorKind::Usage.exit_code());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Production HTTP `dispatch::answer` must classify `node.batch` with
    /// `dry: ""`, `dry: "   "`, `dry: "1"`, `dry: "true"`, `node.format` with
    /// `write: false`, and `msg.inbox` with `no_mark: "true"` as non-writing
    /// BEFORE binding graph files so pending write intents are never replayed.
    #[test]
    fn http_dispatch_batch_dry_empty_and_text_flags_never_replay_pending_intents() {
        use crate::coord::graph_git::tests::Clone;
        let clone = Clone::new();
        let common = mdkg_git::common_dir(&clone.dir).unwrap();
        let graph_ref = mdkg_api::agents::graph_ref(&clone.dir)
            .unwrap()
            .expect("ref mode")
            .name;
        let on = || On {
            root: &clone.dir,
            actor: Some("lane-a".into()),
            caller: Caller::this_process(),
            options: OpenOptions::default(),
            transport: Transport::Http,
            idempotency_key: None,
            cancel: None,
            now_ms: None,
            leases: Default::default(),
            caller_unidentified: false,
            traceparent: None,
        };
        // Seed a real pending intent by blocking the graph ref's lock file
        // while `node.batch` (writing) records its intent & fails publication.
        let ref_lock = common.join(format!("{graph_ref}.lock"));
        std::fs::create_dir_all(ref_lock.parent().unwrap()).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&ref_lock)
            .unwrap();
        let blocked = answer(
            op("node.batch"),
            json!({
                "dry": false,
                "data": {"nodes": [{"key": "P1", "type": "dec", "title": "Pending intent"}]}
            }),
            on(),
        );
        std::fs::remove_file(&ref_lock).unwrap();
        assert_ne!(blocked.failure, None, "blocked write must fail");
        assert_eq!(
            mdkg_graph::intent::pending_count_read_only(&common).unwrap(),
            1,
            "must have 1 pending intent after blocked publish"
        );
        let tip_before = mdkg_git::rev_verify(&clone.dir, &graph_ref)
            .unwrap()
            .expect("graph ref tip");
        let cases = [
            (
                "node.batch",
                json!({
                    "dry": "",
                    "data": {"nodes": [{"key": "H0", "type": "dec", "title": "HTTP empty dry"}]}
                }),
            ),
            (
                "node.batch",
                json!({
                    "dry": "   ",
                    "data": {"nodes": [{"key": "H1", "type": "dec", "title": "HTTP space dry"}]}
                }),
            ),
            (
                "node.batch",
                json!({
                    "dry": "1",
                    "data": {"nodes": [{"key": "H2", "type": "dec", "title": "HTTP 1 dry"}]}
                }),
            ),
            (
                "node.batch",
                json!({
                    "dry": "true",
                    "data": {"nodes": [{"key": "H3", "type": "dec", "title": "HTTP true dry"}]}
                }),
            ),
            ("node.format", json!({"write": false})),
            ("msg.inbox", json!({"no_mark": "true"})),
        ];
        for (name, body) in cases {
            let ans = answer(op(name), body, on());
            assert_eq!(
                ans.failure, None,
                "HTTP {name} failed: {:?}",
                ans.diagnostics
            );
            assert_eq!(ans.envelope["ok"], true, "HTTP {name}: {}", ans.envelope);
            let tip_after = mdkg_git::rev_verify(&clone.dir, &graph_ref)
                .unwrap()
                .expect("graph ref tip");
            assert_eq!(tip_after, tip_before, "HTTP {name} advanced graph ref");
            assert_eq!(
                mdkg_graph::intent::pending_count_read_only(&common).unwrap(),
                1,
                "HTTP {name} replayed pending intent"
            );
        }
        // Invalid conditional flag (`dry: "TRUE"`) must be rejected by decoding
        // without replaying the pending intent or advancing the graph ref.
        let invalid = answer(
            op("node.batch"),
            json!({
                "dry": "TRUE",
                "data": {"nodes": [{"key": "H4", "type": "dec", "title": "HTTP invalid dry"}]}
            }),
            on(),
        );
        assert_eq!(
            invalid.failure,
            Some(mdkg_api::ErrorKind::Usage),
            "invalid dry flag must fail with usage: {:?}",
            invalid.diagnostics
        );
        assert_eq!(
            mdkg_git::rev_verify(&clone.dir, &graph_ref)
                .unwrap()
                .expect("graph ref tip"),
            tip_before,
            "invalid dry flag must not advance graph ref"
        );
        assert_eq!(
            mdkg_graph::intent::pending_count_read_only(&common).unwrap(),
            1,
            "invalid dry flag must not replay pending intent"
        );
    }
}
