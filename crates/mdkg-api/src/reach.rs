//! Reaching a graph's coordinator store on the machine that owns it: a
//! checkout on another machine sends every operation over a configured
//! command transport, one JSON line each way, and never opens a store of its
//! own.
//!
//! - **The route** ([`route`]): the machine-local config,
//!   `<git common dir>/mdkg/config.local.json`, names this machine
//!   (`machine.id`) and, for a graph id, where its store is:
//!   `reach.<graph_id> = {host, root, transport: [argv...]}`. Only that
//!   file chooses the program; no node, mail or request does. `machine
//!   join` writes it ([`join`]), only once the far side has answered
//!   `status` for that graph. The store beside such a config is never
//!   opened ([`mdkg_coord_sqlite::managed::store_routed`]).
//! - **The link** ([`Link`]): the transport's argv, then `--root <root>
//!   serve --stdio`, started through the process registry
//!   ([`mdkg_git::children::spawn`]) under the spawn purpose `Transport`.
//!   One request line ([`Line`]) and one reply line ([`Reply`]) per call,
//!   until the link's stdin closes. A call waits for its reply no longer
//!   than its operation's own deadline ([`deadline`]).
//! - **The far side** ([`answer_line`]): `serve --stdio` answers each line
//!   through the same op table and handlers the CLI uses, admitting only
//!   what [`admit`] admits for the graph it serves, with its caller
//!   unidentified, read-only when the near call was, and under MCP's own
//!   restrictions when the near call came from an MCP server.
//!
//! What a lost answer means is the caller's to reconcile: a write whose
//! transport ended after the request was sent answers `outcome: unknown` with
//! its request id and is never sent again.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use mdkg_format::Code;
use mdkg_format::settings::{Input, Layer};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{Class, Kind, OpSpec, Report};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::migration_fs;

pub mod peer;
mod transport;

/// The line protocol's version: both sides of a link must speak the same one.
pub const PROTOCOL: u32 = 1;

/// The line protocol's one frame limit, in both directions: a request or
/// reply line holds at most this many bytes before its `\n`, which isn't
/// counted. A longer reply ends the link; a longer request is refused
/// before it's sent ([`Link::call`]) and, from a peer that sends one
/// anyway, answered `api.too_large` by `serve --stdio`.
pub const MAX_LINE: usize = 256 << 20;

/// What [`read_line`] read.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// A line of at most `max` bytes, with its `\n` when it had one.
    Line,
    /// A line over `max` bytes: what was read of it is dropped and the rest,
    /// up to its `\n` or the end, skipped unbuffered.
    TooLong,
    /// The input ended before another line.
    End,
}

/// Reads one line of `input` into `line` (which should be empty), keeping
/// at most `max + 1` bytes of it: a line is at most `max` bytes, then its
/// `\n`, which isn't counted; a last line without one is a line too. A
/// longer line is skipped to its end without being held. An error while
/// skipping still answers [`Frame::TooLong`]: the next read meets it.
pub fn read_line(
    input: &mut impl std::io::BufRead,
    line: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Frame> {
    let cap = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    if input.by_ref().take(cap).read_until(b'\n', line)? == 0 {
        return Ok(Frame::End);
    }
    let payload = line.len() - usize::from(line.last() == Some(&b'\n'));
    if payload <= max {
        return Ok(Frame::Line);
    }
    *line = Vec::new();
    let _ = input.skip_until(b'\n');
    Ok(Frame::TooLong)
}

/// What any call may take besides the wait it asks for: the operation's
/// own run time on the far side, a git commit included.
const CALL_BUDGET: Duration = Duration::from_secs(300);

/// One reach entry: where a graph's store is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reach {
    /// The machine that owns the store, as data: messages name it.
    pub host: String,
    /// The graph's root on that machine: the far side's `--root`.
    pub root: String,
    /// The program and its arguments that reach the far machine's mdkg
    /// (`ssh build-box /usr/local/bin/mdkg`, or that mdkg itself on this
    /// machine); `--root <root> serve --stdio` follows them.
    pub transport: Vec<String>,
    /// What any call may take besides the wait it asks for, in seconds:
    /// this machine's own limit for that host (300 s when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

/// A checkout's route to its graph's store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub graph_id: String,
    /// `machine.id`: this machine's name, sent with each request as data.
    pub machine: Option<String>,
    pub reach: Reach,
}

impl Route {
    /// The far side's whole argv: the transport, then `--root <root>
    /// serve --stdio` (and `--peer <name>` when enrolled). For SSH
    /// transports, every appended remote argument is POSIX single-quoted so
    /// the remote login shell passes it literally.
    pub fn argv(&self) -> Vec<String> {
        let mut argv = self.reach.transport.clone();
        let mut remote = vec![
            "--root".to_owned(),
            self.reach.root.clone(),
            "serve".to_owned(),
            "--stdio".to_owned(),
        ];
        if let Some(name) = &self.reach.peer {
            remote.push("--peer".to_owned());
            remote.push(name.clone());
        }
        if transport::is_ssh_transport(&self.reach.transport) {
            argv.extend(remote.into_iter().map(|arg| transport::quote_ssh_arg(&arg)));
        } else {
            argv.extend(remote);
        }
        argv
    }
}

/// The machine-local config of the repository `root` is in.
fn local_config(root: &Path) -> Result<PathBuf, GraphError> {
    Ok(crate::serve::common_dir(root)?
        .join("mdkg")
        .join(mdkg_coord_sqlite::managed::LOCAL_CONFIG))
}

/// The machine-local config at `path`, as JSON: `None` when there's no
/// such file.
fn read_local(path: &Path) -> Result<Option<Value>, GraphError> {
    Input::read(Layer::Local, path)
        .map(|read| read.map(|input| input.value))
        .map_err(|e| GraphError::failure(Code::ConfigUnreadable, e.to_string()))
}

fn invalid(message: impl Into<String>) -> GraphError {
    GraphError::failure(Code::ConfigInvalid, message)
        .with_hint("fix or remove it in <git common dir>/mdkg/config.local.json")
}

/// The route of the checkout at `root`: `None` when it isn't in a git
/// repository, or its machine-local config names no reach for its graph.
/// A reach entry that's there but can't be used is an error, never "no
/// route": a routed checkout never falls back to its own store. So is a
/// config that's there but can't be read as config (not JSON, a link the
/// settings reader refuses): it may name a reach, and the store beside it
/// refuses to open ([`mdkg_coord_sqlite::managed::store_routed`]). A
/// folder that can't be read at all holds no store this process could
/// open either.
pub fn route(root: &Path) -> Result<Option<Route>, GraphError> {
    let Ok(path) = local_config(root) else {
        return Ok(None);
    };
    let local = match read_local(&path) {
        Ok(Some(local)) => local,
        Ok(None) => return Ok(None),
        // Worded as the decision reader words its refusal of the same file
        // (`<file> can't be read`): both fail closed on it.
        Err(e) if std::fs::symlink_metadata(&path).is_ok() => {
            return Err(GraphError::failure(
                Code::ConfigUnreadable,
                format!(
                    "{} can't be read ({}), so nothing runs here until it's fixed: it may route \
                     this checkout to another machine",
                    path.display(),
                    e.diagnostic.message
                ),
            )
            .with_hint("fix or remove <git common dir>/mdkg/config.local.json"));
        }
        Err(_) => return Ok(None),
    };
    let Some(reach) = local.get("reach") else {
        return Ok(None);
    };
    let reach = reach
        .as_object()
        .ok_or_else(|| invalid("`reach` must be an object of graph ids"))?;
    if reach.is_empty() {
        return Ok(None);
    }
    let graph_id = crate::serve::graph_id(root, None)?;
    // A reach for some other graph is a route this checkout can't take, and
    // its store stays shut beside it: refused, never run here.
    let Some(entry) = reach.get(&graph_id) else {
        return Err(GraphError::usage(
            Code::RemoteUnsupported,
            format!(
                "this checkout's graph is {graph_id}, and its machine-local config reaches only {}",
                reach.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        )
        .with_hint(format!(
            "run `machine join {graph_id} ...` for this graph, or remove `reach` from \
             <git common dir>/mdkg/config.local.json"
        )));
    };
    let reach: Reach = serde_json::from_value(entry.clone())
        .map_err(|e| invalid(format!("`reach.{graph_id}` isn't a reach entry: {e}")))?;
    if let Err(why) = transport::validate_route_inputs(&reach.transport, &reach.root) {
        return Err(invalid(format!("`reach.{graph_id}`: {why}")));
    }
    if let Some(name) = &reach.peer {
        peer::check_peer_name(name)?;
    }
    let machine = match local.pointer("/machine/id") {
        None => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return Err(invalid("`machine.id` must be a string")),
    };
    Ok(Some(Route {
        graph_id,
        machine,
        reach,
    }))
}

/// Readies the far side's store at `root` for one read-only request: an
/// ordinary read-only open, closed again before the request runs, so its
/// strict read finds the side files SQLite reads through (SQLite may leave
/// them, empty) instead of being refused for want of them. It never creates,
/// upgrades or writes the store, and holds nothing across requests: a strict
/// read's header check would drop a held connection's locks. It does nothing
/// when there's no store yet, or one it can't read as it is; the request then
/// answers or refuses on its own.
pub fn ready_store_sides(root: &Path) {
    if let Ok(common) = crate::serve::common_dir(root) {
        drop(mdkg_coord_sqlite::Store::open_read_only(
            &mdkg_coord_sqlite::git::store_in(&common),
        ));
    }
}

/// `machine join`'s request: the route to write.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JoinRequest {
    /// The graph's id, as its `.mdkg/config.json` names it.
    pub graph_id: String,
    /// This machine's name (`machine.id`).
    pub machine: String,
    /// The machine that owns the graph's store.
    pub host: String,
    /// The graph's root on that machine.
    pub host_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    /// The program and arguments that reach that machine's mdkg.
    pub transport: Vec<String>,
}

/// What `machine join` wrote and checked.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct JoinData {
    /// The graph this checkout now reaches.
    pub graph_id: String,
    /// This machine's name, `machine.id`.
    pub machine: String,
    /// The machine that owns the graph's store.
    pub host: String,
    /// The graph's root there.
    pub root: String,
    /// The transport's program and arguments.
    pub transport: Vec<String>,
    /// The machine-local config written.
    pub config: String,
    /// The operation the far side answered for this graph before anything
    /// was written: `status`.
    pub checked: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<peer::PeerStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_build_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hub_features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_schema_version: Option<String>,
}

/// `machine join` (R7, `machine.join`): checks the route first, with
/// `status` over its transport for `graph_id`, which the far side refuses
/// unless it serves that graph; only then writes `machine.id` and
/// `reach.<graph_id>` into the machine-local config of the repository the
/// call's folder is in, keeping everything else it holds. A failed check
/// writes nothing. The checkout's own graph, when its config names one,
/// must be `graph_id`.
pub(crate) fn join_op(call: &crate::Call, req: &JoinRequest) -> Report<JoinData> {
    match joined(call, req) {
        Ok(data) => Report::ok(data),
        Err(report) => *report,
    }
}

fn joined(call: &crate::Call, req: &JoinRequest) -> Result<JoinData, Box<Report<JoinData>>> {
    let refuse = |e: GraphError| Box::new(failed(e));
    let root = call.folder();
    if let Ok(own) = crate::serve::graph_id(root, None)
        && own != req.graph_id
    {
        return Err(refuse(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("this checkout's graph is {own}, not {}", req.graph_id),
        )));
    }
    if let Err(why) = transport::validate_route_inputs(&req.transport, &req.host_root) {
        return Err(refuse(GraphError::usage(Code::UsageInvalidArguments, why)));
    }
    if req
        .transport
        .iter()
        .any(|s| s == "--peer" || s.starts_with("--peer="))
    {
        return Err(refuse(GraphError::usage(
            Code::UsageInvalidArguments,
            "place --peer NAME before --transport",
        )));
    }
    if let Some(name) = &req.peer {
        peer::check_peer_name(name).map_err(refuse)?;
    }
    let path = local_config(root).map_err(refuse)?;
    let route = Route {
        graph_id: req.graph_id.clone(),
        machine: Some(req.machine.clone()),
        reach: Reach {
            host: req.host.clone(),
            root: req.host_root.clone(),
            transport: req.transport.clone(),
            timeout_s: None,
            peer: req.peer.clone(),
        },
    };
    let status = crate::registry::find("coordination.status").ok_or_else(|| {
        refuse(GraphError::failure(
            Code::ApiUnsupported,
            "this build has no status",
        ))
    })?;
    let checked = Link::open(&route).map_err(refuse)?.call(
        status,
        json!({}),
        &Calling {
            actor: call.actor(),
            actor_origin: None,
            read_only: true,
            interface: Interface::Cli,
            traceparent: None,
        },
    );
    if checked.failure.is_some() {
        let mut diagnostics = checked.diagnostics;
        if let Some(first) = diagnostics.first_mut() {
            first.message = format!(
                "{}; `status` over the transport failed, so nothing was written",
                first.message
            );
        }
        return Err(Box::new(Report {
            data: None,
            diagnostics,
            failure: checked.failure,
            busy: false,
        }));
    }
    let data = checked.data.unwrap_or_default();
    let peer: Option<peer::PeerStatus> = serde_json::from_value(data["peer"].clone()).ok();
    let features: Vec<String> =
        serde_json::from_value(data["features"].clone()).unwrap_or_default();
    let schema = data["schema_version"].as_str();
    if let Some(name) = &req.peer
        && !(peer.as_ref().is_some_and(|p| {
            &p.name == name
                && p.graph_id == req.graph_id
                && Some(p.actor.as_str()) == call.actor()
                && p.mailbox == p.actor
        }) && peer::FEATURES
            .iter()
            .all(|f| features.iter().any(|s| s == f))
            && schema == Some(crate::STORE_SCHEMA_VERSION))
    {
        return Err(refuse(GraphError::usage(
            Code::RemoteVersion,
            "the hub did not attest the enrolled peer, features and store schema",
        )));
    }
    write_join(&path, &route, &|step| call.fault(step)).map_err(refuse)?;
    Ok(JoinData {
        graph_id: route.graph_id,
        machine: req.machine.clone(),
        host: route.reach.host,
        root: route.reach.root,
        transport: route.reach.transport,
        config: path.display().to_string(),
        checked: "status".to_owned(),
        peer,
        hub_features: features,
        hub_build_commit: data["build_commit"].as_str().map(str::to_owned),
        hub_schema_version: schema.map(str::to_owned),
    })
}

/// Writes `route`'s keys into the machine-local config at `path`, keeping
/// the rest, under the file's own lock (`<path>.lock`, made exclusively):
/// two joins never lose each other's entry, and a held lock refuses. A
/// link at the config's folder (`<common>/mdkg`) is refused before
/// anything is made. The config is published through a new random 0600
/// temporary file beside it ([`migration_fs::write_atomic_private_staged`]),
/// renamed over it with only the old file's owner read and write bits.
/// `fault` runs at `join_staged`, just before the rename.
fn write_join(
    path: &Path,
    route: &Route,
    fault: &dyn Fn(&str) -> Result<(), GraphError>,
) -> Result<(), GraphError> {
    let lock = path.with_extension("json.lock");
    if let Some(folder) = path.parent() {
        if std::fs::symlink_metadata(folder).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(GraphError::failure(
                Code::IoWriteFailed,
                format!(
                    "{} is a link; join won't write through it",
                    folder.display()
                ),
            )
            .with_hint("make it a folder of its own, or remove it"));
        }
        std::fs::create_dir_all(folder).map_err(|e| {
            GraphError::failure(
                Code::IoWriteFailed,
                format!("can't make {}: {e}", folder.display()),
            )
        })?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .map_err(|e| {
            GraphError::conflict(
                Code::IoWriteFailed,
                format!("can't lock {}: {e}", path.display()),
            )
            .with_hint(format!(
                "another join is writing it; retry, or remove {} if none is",
                lock.display()
            ))
        })?;
    let written = (|| {
        let mut local = match read_local(path)? {
            Some(Value::Object(map)) => map,
            Some(_) => return Err(invalid("the machine-local config isn't a JSON object")),
            None => serde_json::Map::new(),
        };
        let object = |v: &mut Value| -> Result<(), GraphError> {
            if v.is_null() {
                *v = json!({});
            }
            v.is_object()
                .then_some(())
                .ok_or_else(|| invalid("`machine` and `reach` must be objects"))
        };
        let machine = local.entry("machine").or_insert(Value::Null);
        object(machine)?;
        machine["id"] = Value::from(route.machine.clone());
        let reach = local.entry("reach").or_insert(Value::Null);
        object(reach)?;
        reach[route.graph_id.as_str()] = serde_json::to_value(&route.reach).unwrap_or_default();
        let mut bytes = serde_json::to_vec_pretty(&Value::Object(local)).unwrap_or_default();
        bytes.push(b'\n');
        // The fault's own error is returned as it is, not as a write's.
        let mut faulted = None;
        let written = migration_fs::write_atomic_private_staged(path, &bytes, &mut || {
            fault("join_staged").map_err(|e| {
                let shown = std::io::Error::other(e.diagnostic.message.clone());
                faulted = Some(e);
                shown
            })
        });
        written.map_err(|e| {
            faulted.unwrap_or_else(|| {
                GraphError::failure(
                    Code::IoWriteFailed,
                    format!("can't write {}: {e}", path.display()),
                )
            })
        })
    })();
    std::fs::remove_file(&lock).ok();
    written
}

/// The interface a request came in on, near side: an MCP server's calls
/// keep MCP's own restrictions on the far side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interface {
    #[default]
    Cli,
    Mcp,
}

/// How the near interface selected a session transition's actor. Both
/// fields are required when present. Old clients send neither.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ActorOrigin {
    pub named: bool,
    pub overridden: bool,
}

/// How a call is made: who acts, whether it's read-only, and from which
/// interface.
#[derive(Debug, Clone, Copy)]
pub struct Calling<'a> {
    pub actor: Option<&'a str>,
    pub actor_origin: Option<ActorOrigin>,
    pub read_only: bool,
    pub interface: Interface,
    /// The near call's W3C trace, which the far call's records carry.
    pub traceparent: Option<&'a str>,
}

/// One request: the graph it's for, the operation's name and request, who
/// acts, how (read-only, from which interface), and this machine's name
/// as data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Line {
    pub v: u32,
    pub id: String,
    /// The graph the request is for: the far side serves no other.
    pub graph: String,
    pub op: String,
    #[serde(default)]
    pub body: Value,
    #[serde(default)]
    pub actor: Option<String>,
    /// Kept outside the operation body so tool arguments cannot set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_origin: Option<ActorOrigin>,
    #[serde(default)]
    pub machine: Option<String>,
    /// The near call was read-only (`--read-only`): the far one opens its
    /// graph read-only too.
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub interface: Interface,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_owner: Option<String>,
    /// The near call's W3C `traceparent`: the far call's records carry it
    /// when it's valid, and no other request's. An older far side ignores
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
}

/// One answer: the request's id, the far build's protocol version, the
/// exit code its CLI would give, and the envelope it would print.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    pub v: u32,
    pub id: String,
    pub exit: u8,
    pub envelope: Value,
}

/// What the far side runs for a request: only `any`-class operations that
/// answer once (no stream), for an agent actor. An operator, launcher or host
/// operation, a stream and a `human:*` actor are refused with
/// `remote.unsupported`; a person's operations never cross a transport.
pub fn admit(op: &OpSpec, actor: Option<&str>) -> Result<(), GraphError> {
    let refused = |why: String| {
        Err(GraphError::usage(Code::RemoteUnsupported, why)
            .with_hint("run it on the machine that owns the graph's store"))
    };
    if op.class != Class::Any {
        return refused(format!(
            "`{}` is a {:?}-class operation, which a reach transport doesn't serve",
            op.cli.join(" "),
            op.class
        ));
    }
    if op.kind == Kind::Stream || op.stream.is_some() {
        return refused(format!(
            "`{}` is a stream, which a reach transport doesn't serve",
            op.cli.join(" ")
        ));
    }
    if let Some(actor) = actor.filter(|a| !a.trim().is_empty()) {
        if mdkg_format::actor::has_person_prefix(actor) {
            return refused("a person's operations aren't sent over a reach transport".to_owned());
        }
        mdkg_format::actor::check_actor(actor)?;
    }
    Ok(())
}

/// How long a call of `op` with `body` waits for its answer, its request's
/// write included: the wait it asks for, and the call's own `budget`.
pub fn deadline(op: &OpSpec, body: &Value, budget: Duration) -> Duration {
    if op.name == "msg.wait" && (body["done"] == true || body["done"] == "true") {
        return budget;
    }
    budget
        .saturating_add(op.wait(body).unwrap_or_default())
        .saturating_add(
            op.asked_wait(body)
                .map(Duration::from_secs)
                .unwrap_or_default(),
        )
}

/// The far side's answer to one request line, on the far side serving the
/// graph `served`: `find` names the operation (the CLI's merged op table),
/// and `run` runs an admitted request through the dispatcher, giving its
/// envelope and exit code. A line that isn't a request, of another
/// protocol version, for another graph, or for an unknown or refused
/// operation is answered with its refusal, and nothing runs.
pub fn answer_line(
    line: &[u8],
    served: &str,
    find: impl Fn(&str) -> Option<&'static OpSpec>,
    run: impl FnOnce(&'static OpSpec, Line) -> (Value, u8),
) -> Reply {
    answer_line_checked(line, served, find, |_| Ok(()), |op, req, ()| run(op, req))
}

pub fn refusal(id: String, command: &str, e: GraphError) -> Reply {
    let exit = e.exit_code();
    let report: Report = Report {
        data: None,
        diagnostics: vec![*e.diagnostic],
        failure: Some(e.kind),
        busy: false,
    };
    let envelope =
        serde_json::to_value(crate::envelope::envelope(command, report)).unwrap_or_default();
    Reply {
        v: PROTOCOL,
        id,
        exit,
        envelope,
    }
}

pub fn answer_line_checked<T>(
    line: &[u8],
    served: &str,
    find: impl Fn(&str) -> Option<&'static OpSpec>,
    check: impl FnOnce(&mut Line) -> Result<T, GraphError>,
    run: impl FnOnce(&'static OpSpec, Line, T) -> (Value, u8),
) -> Reply {
    let mut req: Line = match serde_json::from_slice(line) {
        Ok(req) => req,
        Err(e) => {
            return refusal(
                String::new(),
                "serve",
                GraphError::usage(
                    Code::UsageInvalidArguments,
                    format!("the request line isn't a request: {e}"),
                ),
            );
        }
    };
    if req.v != PROTOCOL {
        let message = version_message(req.v);
        return refusal(
            req.id,
            "serve",
            GraphError::usage(Code::RemoteVersion, message),
        );
    }
    let op = find(&req.op);
    let command = op.map_or_else(|| "serve".to_owned(), |op| op.cli.join("."));
    if req.graph != served {
        let message = format!(
            "this far side serves graph {served}, not {}; nothing ran",
            req.graph
        );
        return refusal(
            req.id,
            &command,
            GraphError::not_found(Code::ApiGraphUnknown, message)
                .with_hint("check the reach's host root: it must be that graph's root"),
        );
    }
    let context = match check(&mut req) {
        Ok(context) => context,
        Err(e) => return refusal(req.id, &command, e),
    };
    let Some(op) = op else {
        return refusal(
            req.id,
            &command,
            GraphError::usage(
                Code::ApiUnsupported,
                format!("{} isn't an operation of this build", req.op),
            ),
        );
    };
    if let Err(e) = admit(op, req.actor.as_deref()) {
        return refusal(req.id, &command, e);
    }
    let id = req.id.clone();
    let (envelope, exit) = run(op, req, context);
    Reply {
        v: PROTOCOL,
        id,
        exit,
        envelope,
    }
}

/// The two versions, as a refusal names them.
fn version_message(far: u32) -> String {
    format!("the far side speaks reach protocol {far}; this build speaks {PROTOCOL}")
}

/// A started transport: its child, the requests its writer thread writes
/// to the child's stdin (and whether each was written), and its reply
/// lines as a reader thread reads them. Neither thread blocks a call past
/// its deadline: a child that stops reading or answering is killed, its
/// whole process group with it.
#[derive(Debug)]
pub struct Link {
    route: Route,
    child: Option<mdkg_git::children::Tracked>,
    requests: Option<mpsc::Sender<(String, Vec<u8>)>>,
    events: mpsc::Receiver<Event>,
    events_tx: mpsc::Sender<Event>,
    watch_owner: Option<String>,
    stderr_open: bool,
    stderr: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    /// The frame limit for requests sent: [`MAX_LINE`], less in tests.
    max_line: usize,
}

/// What a link's threads tell its call, on one channel: the writer's note
/// on a request (by its id: written whole, or not), and the reader's
/// answer line, or how the far side's output ended.
#[derive(Debug)]
enum Event {
    AuthRequired,
    StderrClosed,
    Cancelled,
    Written(String, bool),
    Answer(Vec<u8>),
    Ended(String),
}

/// The part of a call's deadline kept, after its answer's wait, for the
/// writer's note on its request once the link is ended: a far side that
/// took the request whole always counts as having it.
const NOTE_GRACE: Duration = Duration::from_secs(1);

/// Why a call has no answer: the link couldn't start, or ended before its
/// reply, and whether the request had been sent.
#[derive(Debug)]
struct Lost {
    code: Option<Code>,
    sent: bool,
    why: String,
}

impl Lost {
    fn unsent(why: impl Into<String>) -> Self {
        Self {
            code: None,
            sent: false,
            why: why.into(),
        }
    }

    fn interrupted(event: Event, sent: bool) -> Self {
        let (code, why) = if matches!(event, Event::AuthRequired) {
            (
                Code::RemoteAuthRequired,
                "transport requires interactive authentication",
            )
        } else {
            (Code::ApiDraining, "remote call cancelled")
        };
        Self {
            code: Some(code),
            sent,
            why: why.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkCancel(mpsc::Sender<Event>);

impl LinkCancel {
    pub fn cancel(&self) {
        let _ = self.0.send(Event::Cancelled);
    }
}

impl Link {
    pub fn cancel_handle(&self) -> LinkCancel {
        LinkCancel(self.events_tx.clone())
    }

    /// A host's mailbox loop supplies the same generation on each reconnected
    /// link.
    pub fn set_watch_owner(&mut self, owner: Option<String>) -> Result<(), GraphError> {
        if owner.as_ref().is_some_and(|s| !peer::valid_owner(s)) {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "watch_owner must be a lowercase UUIDv7",
            ));
        }
        self.watch_owner = owner;
        Ok(())
    }

    /// Starts the route's transport: its argv, which only the machine-local
    /// config gives. A program that can't start is `remote.unreachable`.
    pub fn open(route: &Route) -> Result<Link, GraphError> {
        if let Err(why) =
            transport::validate_route_inputs(&route.reach.transport, &route.reach.root)
        {
            return Err(GraphError::usage(Code::UsageInvalidArguments, why));
        }
        if let Some(name) = &route.reach.peer {
            peer::check_peer_name(name)?;
        }
        let argv = route.argv();
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = mdkg_git::children::spawn(&mut command).map_err(|e| {
            unreachable(
                route,
                &format!("its transport `{}` couldn't start: {e}", argv[0]),
            )
        })?;
        let (stdin, stdout, stderr) = {
            let mut c = child.child();
            (c.stdin.take(), c.stdout.take(), c.stderr.take())
        };
        let (requests, outgoing) = mpsc::channel::<(String, Vec<u8>)>();
        let (events, received) = mpsc::channel();
        if let Some(mut stdin) = stdin {
            let wrote = events.clone();
            std::thread::spawn(move || {
                for (id, bytes) in outgoing {
                    let done = stdin.write_all(&bytes).and_then(|()| stdin.flush());
                    let failed = done.is_err();
                    if wrote.send(Event::Written(id, done.is_ok())).is_err() || failed {
                        return;
                    }
                }
            });
        }
        let events_tx = events.clone();
        let tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stderr_open = stderr.is_some();
        if let Some(mut stderr) = stderr {
            let events = events.clone();
            let tail = tail.clone();
            std::thread::spawn(move || {
                let mut chunk = [0; 2048];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let mut bytes = tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    bytes.extend_from_slice(&chunk[..n]);
                    let excess = bytes.len().saturating_sub(8192);
                    bytes.drain(..excess);
                    if [
                        b"To authenticate, visit:".as_slice(),
                        b"login.tailscale.com/a/",
                    ]
                    .iter()
                    .any(|needle| bytes.windows(needle.len()).any(|w| w == *needle))
                    {
                        let _ = events.send(Event::AuthRequired);
                        break;
                    }
                }
                let _ = events.send(Event::StderrClosed);
            });
        }
        if let Some(stdout) = stdout {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let read = reply_event(&mut reader, MAX_LINE);
                    let ended = matches!(read, Event::Ended(_));
                    if events.send(read).is_err() || ended {
                        return;
                    }
                }
            });
        }
        Ok(Link {
            route: route.clone(),
            child: Some(child),
            requests: Some(requests),
            events: received,
            events_tx,
            watch_owner: None,
            stderr_open,
            stderr: tail,
            max_line: MAX_LINE,
        })
    }

    /// Whether the link can take another call: its child is still there.
    pub fn alive(&self) -> bool {
        self.requests.is_some()
    }

    /// Runs `op` with `body` as `actor` on the far side, and its report:
    /// the far report, or `remote.unreachable` (exit 69) when the link
    /// ended before its answer. A write whose request was sent answers
    /// `outcome: unknown` with its request id; nothing is sent again.
    pub fn call(&mut self, op: &OpSpec, body: Value, how: &Calling<'_>) -> Report {
        let budget = self
            .route
            .reach
            .timeout_s
            .map_or(CALL_BUDGET, Duration::from_secs);
        self.call_within(op, body, how, budget)
    }

    /// [`Link::call`], with `budget` in place of the route's own: a hook's
    /// call waits no longer than the hook's deadline.
    pub fn call_within(
        &mut self,
        op: &OpSpec,
        body: Value,
        how: &Calling<'_>,
        budget: Duration,
    ) -> Report {
        let actor = how.actor;
        if let Err(e) = admit(op, actor) {
            return failed(e);
        }
        let id = mdkg_format::Uuid7::now().to_string();
        let mut body = body;
        let peer_wait = self.route.reach.peer.is_some() && op.name == "msg.wait";
        let wait = if peer_wait {
            let req: crate::mail::reads::WaitRequest = match serde_json::from_value(body.clone()) {
                Ok(r) => r,
                Err(e) => {
                    return failed(GraphError::usage(
                        Code::UsageInvalidArguments,
                        e.to_string(),
                    ));
                }
            };
            let secs = peer::wait_seconds(&req);
            body["timeout"] = secs.into();
            budget.saturating_add(Duration::from_secs(secs))
        } else {
            deadline(op, &body, budget)
        };
        let watch_owner = if peer_wait && body["watch"].is_string() {
            self.watch_owner.clone()
        } else {
            None
        };
        let line = Line {
            v: PROTOCOL,
            id: id.clone(),
            graph: self.route.graph_id.clone(),
            op: op.name.to_owned(),
            body,
            actor: actor.map(str::to_owned),
            actor_origin: how.actor_origin.filter(|_| op.name == "session.transition"),
            machine: self.route.machine.clone(),
            read_only: how.read_only,
            interface: how.interface,
            watch_owner,
            traceparent: how.traceparent.map(str::to_owned),
        };
        match self.exchange(&line, wait) {
            Ok(reply) => self.answered(op, &id, &reply),
            Err(lost) => self.lost(op, &id, &lost),
        }
    }

    /// Hands `line` to the writer thread and waits, all of it within
    /// `wait`, for its answer and for the writer's note on it. A call that
    /// gets no answer ends the link, then still waits (within `wait`) for
    /// that note before it says whether the request was sent: only a
    /// request the writer reports not written whole is unsent; a far side
    /// that may have taken it whole counts as having it.
    fn exchange(&mut self, line: &Line, wait: Duration) -> Result<Vec<u8>, Lost> {
        let mut bytes = serde_json::to_vec(line).map_err(|e| Lost::unsent(e.to_string()))?;
        // Over the frame limit: never sent, so the outcome is definite and
        // the link stays up for the next call.
        if bytes.len() > self.max_line {
            return Err(Lost {
                code: Some(Code::ApiTooLarge),
                sent: false,
                why: format!(
                    "the request is {} bytes, over the transport's {}-byte line limit; nothing was sent",
                    bytes.len(),
                    self.max_line
                ),
            });
        }
        bytes.push(b'\n');
        let started = std::time::Instant::now();
        let receive_by = |events: &mpsc::Receiver<Event>, by: Duration| {
            events.recv_timeout(by.saturating_sub(started.elapsed()))
        };

        // Drain queued events before handing the writer a new request.
        let mut ended = None;
        loop {
            let event = match &ended {
                Some((_, by)) if self.stderr_open => receive_by(&self.events, *by).ok(),
                _ => match self.events.try_recv() {
                    Ok(event) => Some(event),
                    Err(mpsc::TryRecvError::Empty) if ended.is_none() => break,
                    Err(_) => None,
                },
            };
            match event {
                Some(Event::StderrClosed) => self.stderr_open = false,
                Some(event @ (Event::AuthRequired | Event::Cancelled)) => {
                    self.end();
                    return Err(Lost::interrupted(event, false));
                }
                Some(Event::Ended(why)) => {
                    // The prompt may still be in stderr after stdout closes.
                    ended.get_or_insert_with(|| {
                        (why, wait.min(started.elapsed().saturating_add(NOTE_GRACE)))
                    });
                    self.end();
                }
                Some(Event::Written(..) | Event::Answer(_)) => {}
                None => {
                    self.end();
                    return Err(Lost::unsent(
                        ended.map_or_else(|| "its transport ended".into(), |(why, _)| why),
                    ));
                }
            }
        }
        let requests = self
            .requests
            .as_ref()
            .ok_or_else(|| Lost::unsent("its transport already ended"))?;
        if requests.send((line.id.clone(), bytes)).is_err() {
            self.end();
            return Err(Lost::unsent("its transport took no request"));
        }
        let answer_by = wait.saturating_sub(NOTE_GRACE);
        let mut written: Option<bool> = None;
        let mut answer: Option<Result<Vec<u8>, String>> = None;
        // A prompt may already be in the stderr pipe when stdout closes.
        // Kill the group on EOF and drain that pipe within the existing call deadline.
        let mut end_by = wait;
        while written.is_none()
            || answer.is_none()
            || (matches!(answer, Some(Err(_))) && self.stderr_open)
        {
            let by = if answer.is_none() { answer_by } else { end_by };
            match receive_by(&self.events, by) {
                Ok(Event::StderrClosed) => self.stderr_open = false,
                Ok(event @ (Event::AuthRequired | Event::Cancelled)) => {
                    self.end();
                    return Err(Lost::interrupted(event, written != Some(false)));
                }
                Ok(Event::Written(id, whole)) if id == line.id => written = Some(whole),
                Ok(Event::Written(..)) => {}
                Ok(Event::Answer(reply)) if answer.is_none() => answer = Some(Ok(reply)),
                Ok(Event::Answer(_)) => {}
                Ok(Event::Ended(why)) => {
                    end_by = wait.min(started.elapsed().saturating_add(NOTE_GRACE));
                    answer.get_or_insert(Err(why));
                    self.end();
                }
                Err(mpsc::RecvTimeoutError::Timeout) if answer.is_none() => {
                    answer = Some(Err(format!(
                        "its transport didn't answer within {} s",
                        wait.as_secs()
                    )));
                    self.end();
                }
                Err(_) => break,
            }
        }
        match answer {
            // Its whole line was read: the far side answered it.
            Some(Ok(reply)) => Ok(reply),
            Some(Err(why)) if written == Some(false) => Err(Lost::unsent(format!(
                "{why}, before it took the whole request"
            ))),
            Some(Err(why)) => Err(Lost {
                code: None,
                sent: true,
                why,
            }),
            None => Err(Lost {
                code: None,
                sent: true,
                why: "its transport ended".into(),
            }),
        }
    }

    /// The far reply as the report its CLI would give.
    fn answered(&mut self, op: &OpSpec, id: &str, reply: &[u8]) -> Report {
        let reply: Value = match serde_json::from_slice(reply) {
            Ok(reply) => reply,
            Err(e) => return self.garbled(op, id, &format!("not JSON: {e}")),
        };
        let v = reply.get("v").and_then(Value::as_u64);
        if v != Some(u64::from(PROTOCOL)) {
            self.end();
            let far = v.and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
            return failed(
                GraphError::usage(Code::RemoteVersion, version_message(far)).with_hint(format!(
                    "install the same mdkg build on this machine and on {}",
                    self.route.reach.host
                )),
            );
        }
        let reply: Reply = match serde_json::from_value(reply) {
            Ok(reply) => reply,
            Err(e) => return self.garbled(op, id, &e.to_string()),
        };
        if reply.id != id {
            return self.garbled(op, id, "it answers another request");
        }
        let report = crate::leases::authority::envelope_report(
            &reply.envelope,
            i32::from(reply.exit),
            &op.cli.join("."),
        )
        .unwrap_or_else(|why| self.garbled(op, id, &why));
        if report.failure.is_some()
            && report.diagnostics.iter().any(|d| {
                (op.name == "msg.wait" && d.code == Code::MsgWatchFenced)
                    || (self.route.reach.peer.is_some()
                        && matches!(
                            d.code,
                            Code::ConfigInvalid
                                | Code::ConfigUnreadable
                                | Code::ApiGraphUnknown
                                | Code::GraphIdentityMismatch
                        ))
            })
        {
            self.end();
        }
        report
    }

    /// A reply that isn't one: the link can't be trusted for another call.
    fn garbled(&mut self, op: &OpSpec, id: &str, why: &str) -> Report {
        self.end();
        self.lost(
            op,
            id,
            &Lost {
                code: None,
                sent: true,
                why: format!("its transport's answer isn't one: {why}"),
            },
        )
    }

    /// The report of a call that got no answer.
    fn lost(&self, op: &OpSpec, id: &str, lost: &Lost) -> Report {
        let mut e = match lost.code {
            Some(Code::RemoteAuthRequired) => GraphError::new(
                ErrorKind::Unavailable,
                mdkg_format::Diagnostic::error(Code::RemoteAuthRequired, &lost.why),
            ),
            Some(Code::ApiDraining) => GraphError::conflict(Code::ApiDraining, &lost.why),
            Some(Code::ApiTooLarge) => GraphError::usage(Code::ApiTooLarge, &lost.why),
            _ => {
                let tail = self
                    .stderr
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let why = if tail.is_empty() {
                    lost.why.clone()
                } else {
                    format!("{}: {}", lost.why, String::from_utf8_lossy(&tail))
                };
                unreachable(&self.route, &why)
            }
        };
        if lost.sent && op.kind == Kind::Write {
            e.diagnostic.message = format!(
                "{}; the request {id} was sent, so it may have run there",
                e.diagnostic.message
            );
            e.diagnostic.hint = Some(format!(
                "don't run it again blindly: check on {} whether it landed (`queue list`, \
                 `msg list`), then send it again with the same id where it takes one",
                self.route.reach.host
            ));
            return Report {
                data: Some(json!({"outcome": "unknown", "request_id": id})),
                ..failed(e)
            };
        }
        failed(e)
    }

    /// Ends the link: closes its stdin, kills its child's process group
    /// (a wrapper's descendants too) and reaps the child, on a thread of
    /// its own, so a far side slow to exit holds nothing up.
    fn end(&mut self) {
        self.requests = None;
        if let Some(child) = self.child.take() {
            child.kill_group();
            std::thread::spawn(move || {
                {
                    let mut c = child.child();
                    c.kill().ok();
                    c.wait().ok();
                }
                drop(child);
            });
        }
    }
}

impl Drop for Link {
    /// A link no longer needed: its stdin closes, which ends the far side's
    /// loop, and its child is reaped on a thread of its own.
    fn drop(&mut self) {
        self.requests = None;
        if let Some(child) = self.child.take() {
            std::thread::spawn(move || {
                child.child().wait().ok();
                drop(child);
            });
        }
    }
}

/// The reader's event for the far side's next reply line: one of at most
/// `max` bytes and its `\n` is an answer; one with no `\n` within
/// `max + 1` bytes, or none before the end, was cut off.
fn reply_event(reader: &mut impl std::io::BufRead, max: usize) -> Event {
    let cap = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    let mut line = Vec::new();
    match reader.take(cap).read_until(b'\n', &mut line) {
        Ok(0) => Event::Ended("its transport exited without an answer".into()),
        Ok(_) if line.last() != Some(&b'\n') => {
            Event::Ended("its transport's answer was cut off".into())
        }
        Ok(_) => Event::Answer(line),
        Err(e) => Event::Ended(format!("its transport's answer couldn't be read: {e}")),
    }
}

/// `remote.unreachable` for `route`: exit 69, and nothing ran locally.
fn unreachable(route: &Route, why: &str) -> GraphError {
    GraphError::new(
        ErrorKind::Unavailable,
        mdkg_format::Diagnostic::error(
            Code::RemoteUnreachable,
            format!(
                "this checkout's graph store is on {}, and {why}; nothing ran here",
                route.reach.host
            ),
        )
        .with_hint(format!(
            "check that `{}` reaches {} (`machine join` sets it in <git common dir>/mdkg/config.local.json)",
            route.reach.transport.join(" "),
            route.reach.host
        )),
    )
}

/// A refused or failed call's report.
fn failed<T>(e: GraphError) -> Report<T> {
    Report {
        data: None,
        diagnostics: vec![*e.diagnostic],
        failure: Some(e.kind),
        busy: false,
    }
}

#[cfg(test)]
mod tests;
