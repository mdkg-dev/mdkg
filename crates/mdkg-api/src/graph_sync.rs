//! graph.remote sync for a person (edd-01a18867, section 4): `graph remote
//! approve`, `graph sync`, `graph conflicts` and `graph resolve`, each an
//! operation every interface reaches through the registry. The engine is
//! `mdkg_graph::sync`; this module adds the person check, the protected
//! list (doctor's [`crate::doctor::remote::protected`], whose rows stand on
//! the same pieces), the secret scanner and the reports. A launcher's
//! background sync uses them too: the
//! launcher holds the [`Timer`] and decides when a sync is due (its
//! startup pull, its cadence), and runs each due one with [`run_once`].
//!
//! **Who.** Each of these operations is refused inside an agent's turn
//! (`graph.remote_unapproved` for approve, `graph.sync_in_turn` for the
//! rest): the same outside-turn check delegated decisions use
//! (`mdkg_session::approval::outside_turn`: the turn mark, live launcher
//! turns of this clone, and the process's ancestry). Until person keys
//! land (d-s9), that check is the boundary.
//!
//! They are host operations in a folder: they run on the clone's graph ref
//! and its remote, never over HTTP, and open no graph or store first.

mod resolve;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_graph::graphref;
pub use mdkg_graph::graphref::{Destination, Error as RefError, GraphRef};
use mdkg_graph::sync::guard::{ScanResult, Scanner};
use mdkg_graph::sync::{self, Approval, Guards, Options};
/// A launcher's sync timer and what it says is due: the launcher holds
/// one per checkout and the kernel none.
pub use mdkg_graph::sync::{Due, Timer, Who};
use mdkg_ops::Caller;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::doctor::remote::{protected, tip};
use crate::leases::graph::{graph_error, graph_info, graph_warning};
use crate::record::publish::{Effects, RequestIds};
use crate::shown::shown_path;
use crate::{Call, Report};

pub(crate) use resolve::resolve_op;
pub use resolve::{ResolveData, ResolveRequest, Take};

/// The graph sync record of one conflict.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConflictRecord {
    /// The sync merge commit that took the remote's version.
    pub merge: String,
    pub path: String,
    /// The local version's blob (`null`: the local side deleted it).
    pub local: Option<String>,
    /// The remote version's blob (`null`: the remote deleted it).
    pub remote: Option<String>,
    /// When it was recorded, in Unix seconds.
    pub time: u64,
}

impl From<&sync::Conflict> for ConflictRecord {
    fn from(c: &sync::Conflict) -> Self {
        Self {
            merge: c.merge.clone(),
            path: c.path.clone(),
            local: c.local.clone(),
            remote: c.remote.clone(),
            time: c.time,
        }
    }
}

/// `graph remote approve`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApproveRequest {
    /// Show what would be pinned; pin nothing.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub dry_run: bool,
}

/// `graph remote approve`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ApproveData {
    pub remote: String,
    pub remote_ref: String,
    /// The effective fetch destinations, normalized (host and path).
    pub fetch: Vec<String>,
    /// The effective push destinations, normalized.
    pub push: Vec<String>,
    /// The graph remote is the code's own remote (the personal setup).
    pub code_remote: bool,
    /// What was approved before, when it differs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    /// Written (false on `--dry-run`).
    pub pinned: bool,
}

/// `graph sync`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncRequest {
    /// Pull only.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub no_push: bool,
    /// Accept a remote graph ref that was rewritten (it no longer
    /// descends from the tip this clone last accepted).
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub accept_rewrite: bool,
}

/// `graph sync`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SyncData {
    pub remote: String,
    pub remote_ref: String,
    /// The destination is approved and unchanged: pushes may go there.
    pub approved: bool,
    /// The local graph tip before and after.
    pub before: String,
    pub after: String,
    /// The remote's graph tip after the sync (`null`: it has none).
    pub remote_tip: Option<String>,
    pub pushed: bool,
    /// The local graph holds commits the remote doesn't.
    pub ahead: bool,
    /// Paths a merge took the remote's version of (G12).
    pub conflicts: Vec<ConflictRecord>,
}

/// `graph conflicts`' request: none.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConflictsRequest {}

/// `graph conflicts`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConflictsData {
    pub conflicts: Vec<ConflictRecord>,
}

/// The clone's graph settings, in ref mode only: the repository top the
/// folder `root` is in, opened with the call's git config files.
fn ref_mode(call: &Call, root: &Path) -> Result<(PathBuf, GraphRef), GraphError> {
    let top = crate::leases::repo::Repo::open(root, call.inputs.git_config_files.as_deref(), None)?
        .place
        .top;
    let graph = graphref::resolve(&top).map_err(from_ref)?.ok_or_else(|| {
        graph_error(
            "graph.unsupported",
            format!(
                "graph sync needs ref mode; this clone is in checkout mode (`{} install --setup personal` or `--setup professional --graph-remote <name>`)",
                mdkg_format::program::BIN
            ),
        )
    })?;
    Ok((top, graph))
}

fn from_ref(e: graphref::Error) -> GraphError {
    graph_error(e.code, e.message)
}

/// Ends this thread's graph binding, which holds the shared graph lock
/// while the cache is at the tip: a sync's fast-forward or merge and a
/// resolution take the exclusive lock, which this thread's own shared one
/// would block forever (Terra #17687). Neither reads the cache; the next
/// command binds again and catches its cache up.
fn unbind() {
    crate::leases::graph::unbind();
}

/// Refuses inside an agent's turn, with `code`: `caller` is the process
/// the check judges, as its interface identified it.
pub fn outside_turn(
    top: &Path,
    graph: &GraphRef,
    code: &'static str,
    caller: &Caller,
) -> Result<(), GraphError> {
    let cwd = caller.cwd.clone().unwrap_or_else(|| top.to_path_buf());
    let actor = caller
        .actor
        .clone()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or_default();
    mdkg_session::approval::outside_turn(
        &graph.common,
        &actor,
        &[top, &cwd],
        caller.marked(),
        caller.pid,
    )
    .map_err(|why| {
        graph_error(
            code,
            format!("{why}; a person runs this outside any agent turn, in their own terminal"),
        )
    })
}

/// [`outside_turn`] for a call: refused when the call can't say who its
/// caller is.
fn call_outside_turn(
    call: &Call,
    top: &Path,
    graph: &GraphRef,
    code: &'static str,
) -> Result<(), GraphError> {
    let caller = call.caller().ok_or_else(|| {
        graph_error(
            code,
            "the caller can't be identified; a person runs this outside any agent turn, in \
             their own terminal",
        )
    })?;
    outside_turn(top, graph, code, caller)
}

/// `secret.scan`'s scanner, the one git's hooks run.
#[derive(Debug)]
pub struct HookScanner;

impl Scanner for HookScanner {
    fn scan(&self, common: &Path, commits: &[String]) -> Result<ScanResult, String> {
        let scanned =
            crate::credentials::scan::scan(Path::new("git"), common, commits).map_err(|e| e.0)?;
        Ok(ScanResult {
            finding: scanned.finding.map(|f| (f.commit, f.path)),
            unscanned: scanned.skipped,
        })
    }
}

/// The agent definition check strict validation runs, as the call's host
/// checks definitions: by the host's launcher
/// ([`crate::Options::launcher_definition`]), which parses the whole
/// definition as it runs it, else as the kernel checks its record.
fn definition_check(call: &Call) -> impl Fn(&str, &serde_json::Value) -> Result<(), String> + '_ {
    move |name, value| match call.host().launcher_definition {
        Some(check) => check(name, value.clone())
            .map(|_| ())
            .map_err(|e| e.to_string()),
        None => crate::agents::definition::Definition::split(name, value)
            .map(|_| ())
            .map_err(|e| e.to_string()),
    }
}

/// A call's write effects ([`Effects`]): its fault steps, clock, lease
/// length and session.
fn effects<'a>(
    call: &'a Call,
    fault: &'a dyn Fn(&str) -> Result<(), GraphError>,
    clock: &'a dyn Fn() -> u64,
) -> Effects<'a> {
    Effects {
        fault,
        notices: Vec::new(),
        lease_ttl_ms: call.clock().lease_ttl_ms,
        requests: RequestIds::default(),
        clock,
        session: call.env().session.clone(),
    }
}

/// One sync, for the launcher's timers or a person: `definitions` is the
/// agent definition check strict validation runs, `fx` the caller's write
/// effects, which a replay of pending graph writes (R13) runs with.
pub fn run_once(
    top: &Path,
    graph: &GraphRef,
    who: Who,
    push: bool,
    accept_rewrite: bool,
    definitions: &mdkg_graph::committed::DefinitionCheck<'_>,
    fx: &mut Effects<'_>,
) -> Result<sync::Outcome, graphref::Error> {
    let protected = protected(top, graph);
    let net = sync::net::Git::new(&graph.common, top);
    let fx = RefCell::new(fx);
    // R13: pending write intents are replayed, with the store's record,
    // before sync moves the local graph.
    let replay = |writer: &mdkg_graph::refwrite::RefWriter,
                  lock: &mdkg_graph::refwrite::GraphLock|
     -> Result<(), graphref::Error> {
        crate::record::publish::replay_intents(top, writer, lock, &mut fx.borrow_mut())
            .map_err(|e| graphref::Error::new("graph.intents", e.to_string()))
    };
    sync::run(
        top,
        graph,
        &net,
        &Guards {
            protected: &protected,
            scanner: Some(&HookScanner),
            definitions,
            replay: Some(&replay),
        },
        Options {
            who,
            push,
            accept_rewrite,
        },
    )
}

/// The graph settings of the clone at `top` as they are now; `None` when
/// it isn't in ref mode.
pub fn settings(top: &Path) -> Result<Option<GraphRef>, RefError> {
    graphref::resolve(top)
}

/// The graph ref's tip, read in process (no git), cached while its files
/// are unchanged; `None` when it can't be read.
pub fn local_tip(top: &Path, graph: &GraphRef) -> Option<String> {
    graphref::tip(top, graph).ok()
}

/// The `graph.remote_approve` operation: shows graph.remote's destination
/// and pins it, so graph pushes may go there (G23).
pub(crate) fn remote_approve(call: &Call, req: &ApproveRequest) -> Report<ApproveData> {
    approve_in(call, req.dry_run).map_or_else(crate::op::failed, Report::ok)
}

fn approve_in(call: &Call, dry_run: bool) -> Result<ApproveData, GraphError> {
    let (top, graph) = ref_mode(call, call.folder())?;
    call_outside_turn(call, &top, &graph, "graph.remote_unapproved")?;
    graph.remote.as_ref().ok_or_else(|| {
        graph_error(
            "graph.remote_invalid",
            format!(
                "no mdkg.graph.remote is set: this clone's graph is local only (`{} install --setup personal` or `--setup professional --graph-remote <name>`)",
                mdkg_format::program::BIN
            ),
        )
    })?;
    let now = sync::current(&top, &graph).map_err(from_ref)?;
    let base = sync::net::checkout(&graph.common, &top).map_err(from_ref)?;
    let protected = protected(&top, &graph);
    sync::guard::check_remote_ref(
        &graph.common,
        &now.remote,
        &now.remote_ref,
        graph.main_ref.as_deref(),
        &protected,
    )
    .map_err(from_ref)?;
    let code_remote = sync::guard::check_destination(
        &graph.common,
        &base,
        &now.remote,
        &now,
        graph.main_ref.as_deref(),
    )
    .map_err(from_ref)?;
    let previous = match sync::approval(&top, &graph).map_err(from_ref)? {
        Approval::Changed(why) => Some(why),
        _ => None,
    };
    if !dry_run {
        sync::approve(&top, &graph, &protected).map_err(from_ref)?;
    }
    Ok(ApproveData {
        remote: now.remote,
        remote_ref: now.remote_ref,
        fetch: now.fetch,
        push: now.push,
        code_remote,
        previous,
        pinned: !dry_run,
    })
}

/// The `graph.sync` operation: pulls the graph ref from graph.remote and,
/// once the destination is approved, pushes it.
pub(crate) fn sync(call: &Call, req: &SyncRequest) -> Report<SyncData> {
    let mut notes = Vec::new();
    let ran = sync_in(call, req, &mut notes);
    let mut report = ran.map_or_else(crate::op::failed, Report::ok);
    report.diagnostics.extend(notes);
    report
}

fn sync_in(
    call: &Call,
    req: &SyncRequest,
    notes: &mut Vec<mdkg_format::Diagnostic>,
) -> Result<SyncData, GraphError> {
    let (top, graph) = ref_mode(call, call.folder())?;
    call_outside_turn(call, &top, &graph, "graph.sync_in_turn")?;
    unbind();
    if graph.remote.is_none() {
        return Err(graph_error(
            "graph.remote_invalid",
            "no mdkg.graph.remote is set: this clone's graph is local only",
        ));
    }
    let fault = |step: &str| call.fault(step);
    let now = call.clock().now_ms;
    let clock = move || now;
    let mut fx = effects(call, &fault, &clock);
    let definitions = definition_check(call);
    let out = run_once(
        &top,
        &graph,
        Who::Person,
        !req.no_push,
        req.accept_rewrite,
        &definitions,
        &mut fx,
    );
    notes.append(&mut fx.notices);
    let out = out.map_err(from_ref)?;
    if let Some(backup) = &out.backup {
        notes.push(graph_info(
            "graph.remote_rewritten",
            format!(
                "adopted the rewritten {} from {}, with this clone's own changes since re-applied; the local graph from before is kept at {backup}",
                out.remote_ref, out.remote
            ),
        ));
    }
    for c in &out.conflicts {
        notes.push(graph_warning(
            "graph.sync_conflict",
            format!(
                "{}: the remote's version was taken; the local one is {} in {} (`{}` keeps it)",
                shown_path(&c.path),
                c.local
                    .as_deref()
                    .map_or("deleted", |o| o.get(..12).unwrap_or(o)),
                c.merge.get(..12).unwrap_or(&c.merge),
                resolve_command(&c.path, &c.merge)
            ),
        ));
    }
    Ok(SyncData {
        remote: out.remote,
        remote_ref: out.remote_ref,
        approved: out.approval == Approval::Approved,
        before: out.before,
        after: out.after,
        remote_tip: out.remote_tip,
        pushed: out.pushed,
        ahead: out.ahead,
        conflicts: out.conflicts.iter().map(ConflictRecord::from).collect(),
    })
}

/// The `graph.conflicts` operation: the paths a graph sync merge took the
/// remote's version of.
pub(crate) fn conflicts(call: &Call, _req: &ConflictsRequest) -> Report<ConflictsData> {
    conflicts_in(call).map_or_else(crate::op::failed, Report::ok)
}

fn conflicts_in(call: &Call) -> Result<ConflictsData, GraphError> {
    let (_, graph) = ref_mode(call, call.folder())?;
    let list = sync::conflicts(&graph.common, tip(&graph).as_deref()).map_err(from_ref)?;
    Ok(ConflictsData {
        conflicts: list.iter().map(ConflictRecord::from).collect(),
    })
}

/// The command that keeps the local version of `path` from `merge`, safe
/// to paste (Terra #19803, #19859): options first, then `--`, then the
/// path always single-quoted, so `$(...)`, a quote, a space, a leading `-`
/// or `=` is passed as typed. Hidden characters are escaped, as `graph
/// conflicts` shows them, and `graph resolve` accepts that form for a
/// path recorded with them (Terra #19906).
fn resolve_command(path: &str, merge: &str) -> String {
    format!(
        "{} graph resolve --take local --merge {} -- {}",
        mdkg_format::program::BIN,
        merge.get(..12).unwrap_or(merge),
        mdkg_format::shell::posix_word(
            &shown_path(path),
            None,
            mdkg_format::shell::Apostrophe::DoubleQuoted,
        )
    )
}

/// A refusal for a bad request value, as every operation gives one.
fn usage(message: &str) -> GraphError {
    GraphError::usage(Code::UsageInvalidArguments, message.to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_suggested_resolve_command_quotes_the_path() {
        let merge = "0123456789abcdef0123456789abcdef01234567";
        let cmd = super::resolve_command(".mdkg/$(touch marker) it's.txt", merge);
        assert!(
            cmd.ends_with(
                " graph resolve --take local --merge 0123456789ab -- '.mdkg/$(touch marker) it'\"'\"'s.txt'"
            ),
            "{cmd}"
        );
        for path in ["-team/.mdkg/work/n.md", "=x/.mdkg/n.md"] {
            let cmd = super::resolve_command(path, merge);
            assert!(cmd.ends_with(&format!(" -- '{path}'")), "{cmd}");
        }
        // A hidden character is shown escaped, as `graph conflicts` lists
        // it and `graph resolve` accepts it.
        let cmd = super::resolve_command(".mdkg/a\u{200d}b\nc.md", merge);
        assert!(cmd.ends_with(" -- '.mdkg/a\\u{200d}b\\u{a}c.md'"), "{cmd}");
        // What a POSIX shell passes for the quoted path is the path.
        let path = "-x/.mdkg/$(touch m) it's.txt";
        let cmd = super::resolve_command(path, merge);
        let quoted = cmd.split(" -- ").nth(1).expect("path word");
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("printf '%s' {quoted}")])
            .output()
            .expect("sh");
        assert_eq!(String::from_utf8_lossy(&out.stdout), path);
    }
}
