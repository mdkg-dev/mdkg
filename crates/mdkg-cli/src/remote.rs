//! A routed checkout (REACH1): one whose machine-local config names a reach
//! for its graph ([`mdkg_api::reach::route`]). Every graph operation the
//! CLI or the MCP server dispatches goes over that transport, and this
//! process never opens, creates or reads its own coordinator store: [`run`]
//! takes the command before main reads any of the checkout's graph state,
//! and the dispatcher's calls ([`crate::dispatch::call_with`] and the typed
//! and stream calls) send their request through [`forward`]. A folder
//! operation (`config`, `guard`, `doctor`, `init`, `agents list`) opens no
//! graph and runs here, on this checkout, as it does anywhere; the store
//! itself refuses to open beside a config that names a reach
//! ([`mdkg_coord_sqlite::managed::store_routed`]), so one that would read,
//! copy or restore the store (`doctor`, `verify`, `store restore`) is
//! refused rather than touching it.
//!
//! Links are kept for the process: a CLI call starts one; an MCP session
//! keeps its link for its next call and starts another only while one is
//! busy, so no tool call starts a process once the session's link is up.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use clap::ArgMatches;
use mdkg_api::reach::{Calling, Link, Route};
use mdkg_api::{Code, ErrorKind, GraphError, OpSpec};
use mdkg_format::Diagnostic;
use serde_json::Value;

use crate::{Cli, Command, dispatch, output};

/// This process's route, once main found one.
static ROUTE: OnceLock<Route> = OnceLock::new();

/// Idle links, for the next call.
static LINKS: Mutex<Vec<Link>> = Mutex::new(Vec::new());

/// The last lost write's outcome (`outcome: unknown` and its request id),
/// which the CLI's envelope keeps when a family's printer couldn't
/// ([`lost_outcome`]).
static LOST: Mutex<Option<Value>> = Mutex::new(None);

/// The outcome of this process's last lost write, for the CLI's one
/// envelope printer ([`crate::output::emit`]): a family that decodes its
/// reply as its own type has no place for it.
pub(crate) fn lost_outcome() -> Option<Value> {
    LOST.lock().ok().and_then(|lost| lost.clone())
}

/// The route every call of this process takes, when it's routed.
pub(crate) fn routed() -> Option<&'static Route> {
    ROUTE.get()
}

/// The route `op` takes: a graph operation's, when this process is routed;
/// a folder operation runs here.
pub(crate) fn route_for(op: &OpSpec) -> Option<&'static Route> {
    routed().filter(|_| op.scope == mdkg_api::Scope::Graph)
}

/// The route main sends `cli`'s command over, from the checkout at `root`:
/// none for a folder operation, which runs here (and needs no repository
/// found first; the store fences itself), or where the machine-local
/// config names no reach. A reach that can't be used is an error, never
/// the local store.
pub(crate) fn route(
    cli: &Cli,
    matches: &ArgMatches,
    root: &Path,
) -> Result<Option<Route>, GraphError> {
    let folder = dispatch::moved(name(&cli.command), matches)
        .is_some_and(|op| op.scope != mdkg_api::Scope::Graph);
    if folder {
        return Ok(None);
    }
    mdkg_api::reach::route(root)
}

/// The command's name as the dispatcher routes it: `room <verb>` is the
/// older name of `channel <verb>`.
fn name(command: &Command) -> &'static str {
    match command {
        Command::Room(r) => r.channel_name(),
        command => command.name(),
    }
}

/// `op` with `body`, called as `how` says, run on the far side: its
/// report, as the dispatcher's in-process call gives one.
pub(crate) fn forward(
    route: &Route,
    op: &'static OpSpec,
    body: Value,
    how: &Calling<'_>,
) -> output::Report<Value> {
    let idle = LINKS
        .lock()
        .map(|mut links| links.pop())
        .unwrap_or_default();
    let mut link = match idle {
        Some(link) => link,
        None => match Link::open(route) {
            Ok(link) => link,
            Err(e) => return output::Report::failed(e),
        },
    };
    let report = link.call(op, body, how);
    if report.failure == Some(ErrorKind::Unavailable)
        && let Some(outcome) = &report.data
        && let Ok(mut lost) = LOST.lock()
    {
        *lost = Some(outcome.clone());
    }
    if link.alive()
        && let Ok(mut links) = LINKS.lock()
    {
        links.push(link);
    }
    report.into()
}

/// A stream's refusal on a routed checkout: a transport answers once
/// ([`mdkg_api::reach::admit`]).
pub(crate) fn stream_refused(op: &OpSpec, actor: Option<&str>) -> GraphError {
    mdkg_api::reach::admit(op, actor).err().unwrap_or_else(|| {
        GraphError::usage(
            Code::RemoteUnsupported,
            "a stream isn't served over a reach transport",
        )
    })
}

/// Runs a routed checkout's command: the MCP server, or the operation the
/// command names, sent over the route. A command that isn't an operation
/// (a server, the launcher) is refused, since it would run here, on the
/// local store. Nothing of the checkout's graph is read first: its graph
/// is the far side's.
pub(crate) fn run(cli: Cli, matches: &ArgMatches, root: &Path, route: Route) -> u8 {
    ROUTE.set(route).ok();
    if matches!(cli.command, Command::Mcp) {
        let named = mdkg_ops::caller::named(cli.actor.as_deref(), crate::caller().actor.as_deref());
        return crate::mcp::serve(root, named, None);
    }
    let named = mdkg_ops::caller::named(cli.actor.as_deref(), crate::caller().actor.as_deref())
        .map(|(a, _)| a);
    let (actor, _) = dispatch::actor(&named, false, root, cli.actor.clone());
    let name = name(&cli.command);
    let json = cli.command.json();
    let Some(op) = dispatch::moved(name, matches) else {
        let d = Diagnostic::error(
            Code::RemoteUnsupported,
            format!(
                "`{}` runs on the machine that owns the graph's store, not over a reach transport",
                name.replace('.', " ")
            ),
        )
        .with_hint("run it there, or remove this graph's reach from <git common dir>/mdkg/config.local.json");
        let report: output::Report<()> = output::Report {
            data: None,
            diagnostics: vec![d],
            failure: Some(ErrorKind::Usage),
        };
        return output::emit(name, json, report, |_| {});
    };
    let global = dispatch::Global {
        root,
        actor,
        actor_named: named.is_some(),
        actor_override: cli.actor.is_some(),
        caller: crate::caller().clone(),
        json,
        options: dispatch::options(mdkg_api::Upgrade::for_this_process(), cli.read_only),
    };
    crate::run_moved(cli.command, op, matches, global)
}
