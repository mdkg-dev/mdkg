//! The operation registry: one static table, one [`OpSpec`] per operation.
//!
//! The adapters are generated from or checked against it: HTTP routes come
//! from [`OpSpec::http`], MCP's tools from [`OpSpec::mcp`], and every
//! CLI `--json` command is listed here or in [`NOT_OPS`], with why it isn't
//! an operation. [`check`] holds the rules every entry keeps.

use std::path::Path;

use crate::sub::Opened;
use crate::{Ctx, Report, Request};

mod table;

/// What an operation does to state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// No effects.
    Read,
    /// Changes state in one store transaction, with its log record.
    Write,
    /// A cursor-driven event stream (SSE over HTTP).
    Stream,
}

/// Whether an operation takes an idempotency key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyed {
    /// Locally accepted, not required (A13); every write served over HTTP
    /// requires one instead (S10).
    Accepted,
    /// Required on every interface.
    Required,
    /// Reads and streams: a key means nothing.
    Meaningless,
}

/// Who may call an operation (the edd's Authority section).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Reads, and the writes of an actor's own work.
    Any,
    /// About the system rather than a node; names the acting person.
    Operator,
    /// Only the machine's own bound launcher actor (S27).
    Launcher,
    /// Only on the coordinator's host, never over HTTP.
    Host,
}

/// Whether a `human:*` actor may call an operation over the network (S20,
/// S41).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Person {
    /// Never over the network.
    None,
    /// Without a person signature: reads, acks of their own mailbox,
    /// leaving a channel.
    Allowlist,
    /// Only with a person signature from one of their enrolled keys.
    Signed,
}

/// An HTTP method. Reads are `GET`, writes are `POST` (S4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
        }
    }
}

/// An operation's HTTP route: A2's path template, with `{name}` segments,
/// and a write's `:verb` on its last segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub method: Method,
    pub path: &'static str,
}

/// How the common kernel opening checks an operation's coordinator store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreOpening {
    /// Normal opening: check versions and apply the caller's upgrade/recovery policy.
    Checked,
    /// Read a snapshot, refusing any upgrade or crash recovery unchanged.
    Snapshot,
    /// None at the opening: the handler checks its request first, then
    /// opens the store itself under the same version checks and the
    /// caller's upgrade policy, so a request it refuses touches no store.
    Handler,
}

/// One operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpSpec {
    /// Dotted and stable, such as `lease.claim`.
    pub name: &'static str,
    pub kind: Kind,
    /// The capability a coordinator lists when it serves this (A17).
    pub capability: &'static str,
    /// The CLI's command words (`["claim"]`, `["msg", "send"]`).
    pub cli: &'static [&'static str],
    /// The operation's MCP tools, the only place a tool is declared: the
    /// MCP server lists exactly these. Empty when there's no tool.
    pub mcp: &'static [Tool],
    /// The canonical schemas when the row's single tool uses its typed
    /// request and reply. Older tools declare their own argument surface.
    pub mcp_schemas: Option<&'static McpSchemas>,
    /// The HTTP route; `None` when it isn't served.
    pub http: Option<Route>,
    /// Schema ids of the canonical request and of the result. The request's
    /// is empty while the operation runs as its CLI command, whose
    /// arguments are the request (0.7.1).
    pub input_schema: &'static str,
    pub output_schema: &'static str,
    pub keyed: Keyed,
    pub class: Class,
    pub person: Person,
    /// Whether `plan` needs the caller's checkout.
    pub remote_plan: bool,
    /// The operation runs even when its local coordinator store is
    /// unavailable, and its handler receives that local failure: it
    /// contacts a configured lease authority and reports both results, or,
    /// as a report, warns that the coordinator was skipped and answers
    /// without it.
    pub authority_leg: bool,
    /// Whether the same call made again has no effect beyond the first, so
    /// a client may retry it after a lost answer: its MCP tool's
    /// `idempotentHint`. False for a write that appends (a message) or
    /// that selects what it takes (an unnamed queue claim).
    pub idempotent: bool,
    /// Store preflight, independent of the call's write switch.
    pub store_opening: StoreOpening,
    /// Whether the operation reads the graph's files: in graph-ref mode its
    /// interface binds the graph ref for the call, and its handler reads
    /// them where the call says (`mdkg_api::Call::files`), never the
    /// checkout.
    pub graph_files: bool,
    /// Whether the operation acts as someone: a call that names no actor
    /// runs only an operation that needs none, a read of class `Any`.
    pub needs_actor: bool,
    /// The operation's one implementation, once its family has moved into
    /// the kernel's library; `None` while it still runs as its CLI command.
    /// A stream's is [`OpSpec::stream`] instead.
    pub handler: Option<Handler>,
    /// A stream operation's one implementation, once its family has moved:
    /// it opens the subscription.
    pub stream: Option<StreamHandler>,
    /// A flag value the row requires: the operation is its CLI command run
    /// with that value (`doctor --only store`), and the command without it
    /// is another operation or none. `None` for a command that is the
    /// operation whatever its flags.
    pub when: Option<When>,
    /// Where the operation runs: on an opened graph, or in a folder with
    /// no graph opened ([`Scope`]).
    pub scope: Scope,
}

/// One MCP tool of an operation (its row's [`OpSpec::mcp`]), run by its
/// row's handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool {
    pub name: &'static str,
    /// The tool's title, description and arguments: what MCP lists.
    pub contract: Contract,
}

/// The schemas generated from a typed operation, and any notice that must
/// accompany its reply in MCP's structured content.
#[derive(Debug, Clone, Copy)]
pub struct McpSchemas {
    /// Generate the input and output schemas for this envelope schema id.
    pub generate: fn(&str) -> (serde_json::Value, serde_json::Value),
    /// The notice accompanying the structured envelope and text reply.
    pub notice: Option<&'static str>,
}

impl PartialEq for McpSchemas {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::fn_addr_eq(self.generate, other.generate) && self.notice == other.notice
    }
}

impl Eq for McpSchemas {}

/// A tool's contract: what MCP lists for it and the arguments it takes, a
/// chosen subset of its command's (or, for a one-op tool, the fields of
/// the one op it builds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contract {
    pub title: &'static str,
    pub description: &'static str,
    pub args: &'static [Arg],
    pub required: &'static [&'static str],
    /// Its `readOnlyHint`.
    pub read_only: bool,
    /// Its `destructiveHint`: whether a call may overwrite, rewrite,
    /// remove or retire what's there (a file, a ref, a record's state,
    /// another holder's lease, mail it acks). False for a read, and for a
    /// write that only adds records or advances the caller's own
    /// bookkeeping (a renewal, a touch).
    pub destructive: bool,
    /// The untrusted-data notice ahead of its results, for a tool whose
    /// results can carry text, names or paths other people or agents
    /// wrote; `None` for one whose results are mdkg's own words or the
    /// caller's own input. A mail tool's notice names the writers it
    /// found instead, and falls back to this one.
    pub notice: Option<&'static str>,
    /// Results carry messages from other agents, labelled untrusted.
    pub mail: bool,
    /// An argument the tool doesn't require, given as JSON `null`, is
    /// taken as omitted rather than refused for its type: the contract a
    /// tool kept when it moved onto its row's generic dispatch
    /// (`review_finding`, MCPAUTH).
    pub null_omits: bool,
}

/// One argument a tool or served call accepts, and the CLI argument it
/// becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arg {
    /// A positional value, passed after `--` so it can't be read as a flag.
    Positional(&'static str),
    /// One or more positional values, as a string or an array of strings.
    Positionals(&'static str),
    /// `--flag=value` once per value, as a string or an array of strings.
    Repeated(&'static str, &'static str),
    /// Any JSON value, sent on the CLI's stdin for `--flag=-`.
    Data(&'static str, &'static str),
    /// `--flag=value`.
    Text(&'static str, &'static str),
    /// A comma-separated list, given as a string or an array of strings.
    List(&'static str, &'static str),
    Integer(&'static str, &'static str),
    /// A whole number of at least the third field (a cursor or seconds: 0;
    /// a limit: 1).
    Count(&'static str, &'static str, u64),
    /// `--flag` when true.
    Flag(&'static str, &'static str),
}

impl Arg {
    /// The argument's name in a request.
    pub fn key(self) -> &'static str {
        match self {
            Arg::Positional(k)
            | Arg::Positionals(k)
            | Arg::Repeated(k, _)
            | Arg::Data(k, _)
            | Arg::Text(k, _)
            | Arg::List(k, _)
            | Arg::Integer(k, _)
            | Arg::Count(k, ..)
            | Arg::Flag(k, _) => k,
        }
    }
}

/// Where an operation runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// On one opened graph: the kernel opens it, and its store, first.
    Graph,
    /// In a folder, with no graph or store opened: an operation that
    /// works where there's no graph yet or a broken one (`config show`,
    /// `doctor --only store`). It has no HTTP route, since a served path
    /// names a graph.
    Folder,
}

/// The flag value an [`OpSpec`] requires of its CLI command: the argument
/// `arg` (its id, as the CLI parses it) given as `value`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct When {
    pub arg: &'static str,
    pub value: &'static str,
}

/// An operation's one implementation, in its JSON form: the call's
/// context and its graph, the canonical request in, the report out. The
/// library builds it from the typed function (`mdkg_api::op!`), so the two
/// forms can't differ; every interface reaches it through the library's
/// `Call::run`, never with a context of its own (D1, 2026-11-13).
#[derive(Clone, Copy)]
pub struct Handler(pub fn(&Ctx, &dyn GraphRef, &Request) -> Report);

impl Handler {
    /// Runs the operation on `request`, in `ctx`, on `graph`.
    pub fn call(&self, ctx: &Ctx, graph: &dyn GraphRef, request: &Request) -> Report {
        (self.0)(ctx, graph, request)
    }
}

/// The graph a handler runs on, as the library opened it: one exact root,
/// its coordinator store, and the switches it was opened with. A method
/// joins it only when a moved operation needs one.
pub trait GraphRef: std::any::Any + Send + Sync {
    /// The graph's root: the top folder of its checkout, as opened.
    fn root(&self) -> &Path;
    /// The coordinator store's file, found from the root with no `git`
    /// process; it may not exist yet. `None` for a graph no git repository
    /// holds, which has no store.
    fn store_path(&self) -> Option<&Path>;
    /// Whether the graph was opened for queries only: no store write at
    /// all.
    fn read_only(&self) -> bool;
    /// The value itself, so the library's typed form finds its own call
    /// in the one it's given.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// A stream operation's one implementation, in its JSON form: the call's
/// context and its graph, the canonical request in, the open subscription
/// ([`crate::sub::Feed`]) out. The library builds it from the typed function
/// (`mdkg_api::stream!`), and every interface reaches it through the
/// library's `Call::stream`.
#[derive(Clone, Copy)]
pub struct StreamHandler(pub fn(&Ctx, &dyn GraphRef, &Request) -> Opened);

impl StreamHandler {
    /// Opens the subscription `request` asks for, in `ctx`, on `graph`.
    pub fn call(&self, ctx: &Ctx, graph: &dyn GraphRef, request: &Request) -> Opened {
        (self.0)(ctx, graph, request)
    }
}

impl PartialEq for StreamHandler {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for StreamHandler {}

impl std::fmt::Debug for StreamHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StreamHandler(..)")
    }
}

impl PartialEq for Handler {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for Handler {}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handler(..)")
    }
}

/// A long poll: a read that holds its request until it has something to
/// answer or its own wait ends, then answers once. `msg wait` is A2's
/// stream that ends at its first match, served as one response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LongPoll {
    /// The argument that gives the wait, in seconds, as the CLI's flag.
    pub arg: &'static str,
    /// The wait when the request gives none, and the longest it may ask
    /// for: the command's own.
    pub default_secs: u64,
    pub max_secs: u64,
    /// The wait over MCP when the call gives none: under the clients'
    /// default tool timeouts (OpenCode 60 s, Codex 120 s). A longer one
    /// asked for is cut to `max_secs`, as served.
    pub mcp_default_secs: u64,
}

/// Every long poll, by operation name. Beside [`OPS`] rather than an
/// [`OpSpec`] field, so the `OpSpec` literals other crates' tests build
/// keep compiling.
pub static LONG_POLLS: &[(&str, LongPoll)] = table::LONG_POLLS;

/// A read whose request may hold its answer until there's news, up to the
/// seconds its `arg` asks: a page that waits (`agents events --wait`), not
/// a long poll. Every interface that runs a call counts it among its
/// waiting calls, and cuts it to what the interface's own timeout leaves
/// room for; HTTP doesn't hold one (a served wait is a long poll's
/// `:wait` route).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    /// The argument that gives the wait, in seconds, as the CLI's flag.
    pub arg: &'static str,
    /// The longest an MCP call waits: under its call timeout, so its
    /// answer always comes back.
    pub mcp_max_secs: u64,
}

/// Every read that may wait, by operation name, beside [`OPS`] as
/// [`LONG_POLLS`] is.
pub static WAITS: &[(&str, Wait)] = table::WAITS;

impl OpSpec {
    /// Whether this operation's request may wait for news, and how.
    pub fn waits(&self) -> Option<&'static Wait> {
        WAITS
            .iter()
            .find(|(name, _)| *name == self.name)
            .map(|(_, wait)| wait)
    }

    /// The seconds a request with these arguments asks to wait, for an
    /// operation that [`OpSpec::waits`]: its wait argument as a whole
    /// number, or a string of one as a query gives it; `None` when it asks
    /// none, zero, or nothing readable.
    pub fn asked_wait(&self, args: &serde_json::Value) -> Option<u64> {
        let wait = self.waits()?;
        args.get(wait.arg)
            .and_then(|v| match v {
                serde_json::Value::Number(n) => n.as_u64(),
                serde_json::Value::String(s) => s.trim().parse().ok(),
                _ => None,
            })
            .filter(|n| *n > 0)
    }

    /// Whether this operation is a long poll, and how it waits.
    pub fn long_poll(&self) -> Option<&'static LongPoll> {
        LONG_POLLS
            .iter()
            .find(|(name, _)| *name == self.name)
            .map(|(_, poll)| poll)
    }

    /// How long a request with these arguments may wait before the
    /// command answers, for a long poll: its wait argument (a whole number
    /// of seconds, or a string of one as a query gives it), at most the
    /// longest, or the default when it gives none or none readable. The
    /// request itself takes this plus the command's own run time, so a
    /// limit on it allows more.
    pub fn wait(&self, args: &serde_json::Value) -> Option<std::time::Duration> {
        let poll = self.long_poll()?;
        let given = args.get(poll.arg).and_then(|v| match v {
            serde_json::Value::Number(n) => n.as_u64(),
            serde_json::Value::String(s) => s.trim().parse().ok(),
            _ => None,
        });
        let secs = given.map_or(poll.default_secs, |n| n.min(poll.max_secs));
        Some(std::time::Duration::from_secs(secs))
    }

    /// A create: a write that is `POST {collection}`, with no `:verb`
    /// (S4), answered with 201.
    pub fn creates(&self) -> bool {
        self.kind == Kind::Write
            && self.http.is_some_and(|r| {
                r.method == Method::Post && !r.path.rsplit('/').next().unwrap_or("").contains(':')
            })
    }
}

impl Route {
    /// The `{name}` placeholders of the path, in order: what the router's
    /// values are, one each.
    pub fn names(&self) -> impl Iterator<Item = &'static str> {
        let path: &'static str = self.path;
        path.split('/').filter_map(|seg| {
            let open = seg.find('{')?;
            let close = seg.find('}')?;
            seg.get(open + 1..close)
        })
    }

    /// A request's arguments: the JSON `body` (an object, or none), with
    /// each path value, decoded once by the router, under its placeholder's
    /// name. A body that names a path value too is refused, never merged;
    /// the message names the argument, never a value.
    pub fn bind(
        &self,
        params: Vec<String>,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        use serde_json::{Map, Value};
        let mut args = match body {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m,
            Some(_) => return Err("the request body isn't a JSON object".into()),
        };
        let names: Vec<&str> = self.names().collect();
        if names.len() != params.len() {
            return Err(format!(
                "the path has {} values, its route {}",
                params.len(),
                names.len()
            ));
        }
        for (name, value) in names.into_iter().zip(params) {
            if args.contains_key(name) {
                return Err(format!("`{name}` is in the path, so not in the body"));
            }
            args.insert(name.to_string(), Value::String(value));
        }
        Ok(Value::Object(args))
    }
}

/// The builders the operation table uses (`mdkg_api::registry`).
impl OpSpec {
    pub const fn tools(mut self, mcp: &'static [Tool]) -> Self {
        self.mcp = mcp;
        self
    }

    pub const fn class(mut self, class: Class) -> Self {
        self.class = class;
        self
    }

    pub const fn capability(mut self, capability: &'static str) -> Self {
        self.capability = capability;
        self
    }

    /// Only the coordinator: no checkout needed to plan it.
    pub const fn coordinator(mut self) -> Self {
        self.remote_plan = false;
        self
    }

    /// Not safe to retry: the same call again does more ([`OpSpec::idempotent`]).
    pub const fn not_idempotent(mut self) -> Self {
        self.idempotent = false;
        self
    }

    /// Can report an authority result beside a local store failure.
    pub const fn authority_leg(mut self) -> Self {
        self.authority_leg = true;
        self
    }

    /// Selects the store preflight; it never changes the call's write switch.
    pub const fn store_opening(mut self, opening: StoreOpening) -> Self {
        self.store_opening = opening;
        self
    }

    /// Reads the graph's files ([`OpSpec::graph_files`]).
    pub const fn graph_files(mut self) -> Self {
        self.graph_files = true;
        self
    }

    /// Runs with no actor named ([`OpSpec::needs_actor`]).
    pub const fn no_actor(mut self) -> Self {
        self.needs_actor = false;
        self
    }

    /// The row is its CLI command run with `arg` given as `value`.
    pub const fn when(mut self, arg: &'static str, value: &'static str) -> Self {
        self.when = Some(When { arg, value });
        self
    }

    /// The row runs in a folder, with no graph opened ([`Scope::Folder`]).
    pub const fn folder(mut self) -> Self {
        self.scope = Scope::Folder;
        self
    }
}

/// Capabilities this binary ships (A17), also reported by `version --json`.
/// One is added when its feature ships, and never removed within v1.
pub static CAPABILITIES: &[&str] = &[
    "agents.delivery.digest",
    "agents.status.reattach",
    "agents.stop.drain",
    "channels",
    "events",
    "events.agents",
    "git.serve",
    "ledger",
    "machine.show",
    "msg.relay_in",
    "msg.watch",
    "node.extensions",
    "refs.foreign",
    "run.wrapper",
    "serve.local",
    "turn.output",
];

/// Names reserved for the broader serve API, including the `api.v1`
/// default on registry rows. The CLI advertises `serve.local` for both its
/// Unix socket and optional loopback listener.
static DRAFT_CAPABILITIES: &[&str] = &[
    "api.v1",
    "serve",
    "serve.tcp",
    "machines.enroll",
    "api.check",
    "serve.socket",
    "machines.report",
    "placement",
    "client.remote",
    "turn.provenance",
    "turn.proxy",
    "person.keys",
];

/// A CLI command that is never an operation, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotOp {
    /// Command words, as a prefix: `["serve"]` covers every `serve …`
    /// subcommand.
    pub cli: &'static [&'static str],
    pub reason: &'static str,
}

impl NotOp {
    pub const fn new(cli: &'static [&'static str], reason: &'static str) -> Self {
        Self { cli, reason }
    }
}

/// CLI commands that are never operations: setup and maintenance, the
/// servers' and the supervisor's own lifecycles, aliases of operations,
/// and the networked serve parked until its later design.
pub static NOT_OPS: &[NotOp] = table::NOT_OPS;

/// The CLI's other spelling of `skills` (0.6.0's command): its parser
/// takes it from here.
pub const SKILLS_ALIAS: &str = "skill";
/// The CLI's other spelling of `hooks`: its parser takes it from here.
pub const HOOKS_ALIAS: &str = "hook";

/// Every first word the CLI accepts: each operation's in `ops` and each
/// excluded command's ([`NOT_OPS`]), the aliases above, and `help`.
pub fn command_words(ops: &[OpSpec]) -> std::collections::BTreeSet<&'static str> {
    ops.iter()
        .map(|op| op.cli[0])
        .chain(NOT_OPS.iter().map(|n| n.cli[0]))
        .chain([SKILLS_ALIAS, HOOKS_ALIAS, "help"])
        .collect()
}

/// Why the command `words` isn't an operation, when it isn't one.
pub fn not_an_op(words: &[&str]) -> Option<&'static str> {
    NOT_OPS
        .iter()
        .find(|n| words.starts_with(n.cli))
        .map(|n| n.reason)
}

/// The rules every entry of `ops` keeps; each broken one, as text.
pub fn check(ops: &[OpSpec]) -> Vec<String> {
    let mut broken = Vec::new();
    let mut names = std::collections::HashSet::new();
    let mut routes = std::collections::HashSet::new();
    for op in ops {
        let n = op.name;
        if !names.insert(n) {
            broken.push(format!("{n}: the name is listed twice"));
        }
        if !dotted(n) {
            broken.push(format!("{n}: the name isn't dotted snake_case"));
        }
        if !CAPABILITIES.contains(&op.capability) && !DRAFT_CAPABILITIES.contains(&op.capability) {
            broken.push(format!("{n}: the capability isn't listed"));
        }
        if op.cli.is_empty() {
            broken.push(format!("{n}: no CLI command words"));
        }
        // A command that isn't an operation may still be one when run with
        // a flag value a row requires (`doctor --only store`).
        if not_an_op(op.cli).is_some() && op.when.is_none() {
            broken.push(format!("{n}: its CLI command isn't an operation"));
        }
        if op.when.is_some() && (!op.mcp.is_empty() || op.http.is_some()) {
            broken.push(format!(
                "{n}: a row that requires a flag value has no MCP tool or route, \
                 which don't carry the flag"
            ));
        }
        // The flag picks the operation, not the envelope: the row answers
        // with its command's schema, as the command does without the row.
        if op.when.is_some() && op.output_schema != format!("mdkg.{}.v1", op.cli.join(".")) {
            broken.push(format!(
                "{n}: a row that requires a flag value answers with its command's schema"
            ));
        }
        // A served path names a graph; a folder row runs where there's none.
        if op.scope == Scope::Folder && op.http.is_some() {
            broken.push(format!("{n}: a folder row has no HTTP route"));
        }
        // Folder trust lasts only while the handler runs. A subscription
        // would keep reading after the handler returns, so folder operations
        // cannot stream.
        if op.scope == Scope::Folder && (op.kind == Kind::Stream || op.stream.is_some()) {
            broken.push(format!("{n}: a folder row doesn't stream"));
        }
        // An MCP tool runs the CLI command (S16).
        if !op.mcp.is_empty() && op.cli.is_empty() {
            broken.push(format!("{n}: an MCP tool without a CLI command"));
        }
        if op.mcp_schemas.is_some() && (op.mcp.len() != 1 || op.handler.is_none()) {
            broken.push(format!(
                "{n}: generated schemas need one MCP tool and a handler"
            ));
        }
        for tool in op.mcp {
            let (t, c) = (tool.name, &tool.contract);
            // A read changes nothing, so it destroys nothing.
            if c.read_only && c.destructive {
                broken.push(format!("{n}: {t} is read-only and destructive"));
            }
            // One notice per tool: a generated tool's structured reply
            // declares the one its contract frames results with.
            if let Some(schemas) = op.mcp_schemas
                && schemas.notice != c.notice
            {
                broken.push(format!(
                    "{n}: {t}'s notice differs from its generated schema's"
                ));
            }
        }
        match op.kind {
            Kind::Read | Kind::Stream if op.keyed != Keyed::Meaningless => {
                broken.push(format!("{n}: a read or stream takes no key"));
            }
            Kind::Write if op.keyed == Keyed::Meaningless => {
                broken.push(format!("{n}: a write takes a key"));
            }
            _ => {}
        }
        // A stream opens a subscription; anything else answers once.
        if op.kind == Kind::Stream && op.handler.is_some() {
            broken.push(format!(
                "{n}: a stream's implementation opens a subscription"
            ));
        }
        if op.kind != Kind::Stream && op.stream.is_some() {
            broken.push(format!("{n}: only a stream opens a subscription"));
        }
        // Setup on the host, in a folder (init), may run before anyone is
        // named: it's never served, and names its own default.
        let host_setup = op.class == Class::Host && op.scope == Scope::Folder;
        if !op.needs_actor && !host_setup && (op.kind != Kind::Read || op.class != Class::Any) {
            broken.push(format!(
                "{n}: only a read any caller may make, or setup on the host in a folder, \
                 runs with no actor"
            ));
        }
        if op.person != Person::None && op.http.is_none() {
            broken.push(format!("{n}: a person reaches only a served operation"));
        }
        if op.person == Person::Allowlist && op.class != Class::Any {
            broken.push(format!(
                "{n}: only an `any` operation is open to a person without a signature"
            ));
        }
        if let Some(route) = op.http {
            if op.class == Class::Host {
                broken.push(format!("{n}: a host operation is never served"));
            }
            // `{id}` and `{lease_id}` match the same requests.
            if !routes.insert((route.method, placeholders_blank(route.path))) {
                broken.push(format!("{n}: the route is listed twice"));
            }
            if let Err(why) = template(route.path) {
                broken.push(format!("{n}: {why}"));
            }
            let verb = route
                .path
                .rsplit('/')
                .next()
                .is_some_and(|last| last.contains(':'));
            match (op.kind, route.method) {
                (Kind::Write, Method::Post) => {}
                (Kind::Write, Method::Get) => {
                    broken.push(format!("{n}: a write is a POST"));
                }
                // A long read may be `POST {path}:read` (S4).
                (Kind::Read, Method::Post) if !route.path.ends_with(":read") => {
                    broken.push(format!("{n}: a read is a GET, or a POST to `:read`"));
                }
                (Kind::Stream, Method::Post) => {
                    broken.push(format!("{n}: a stream is a GET"));
                }
                _ => {}
            }
            if verb && op.kind == Kind::Stream {
                broken.push(format!("{n}: a stream's path has no verb"));
            }
            let waits = route.path.ends_with(":wait");
            if waits != op.long_poll().is_some() {
                broken.push(format!("{n}: a long poll, and only one, is a `:wait`"));
            }
        }
        if op.waits().is_some() && (op.kind != Kind::Read || op.long_poll().is_some()) {
            broken.push(format!(
                "{n}: a read that waits is a read, and not a long poll"
            ));
        }
        if let Some(poll) = op.long_poll() {
            if op.kind != Kind::Read || op.http.is_none_or(|r| r.method != Method::Get) {
                broken.push(format!("{n}: a long poll is a served GET read"));
            }
            if poll.max_secs == 0 || poll.default_secs > poll.max_secs {
                broken.push(format!(
                    "{n}: a long poll's default wait is within its longest"
                ));
            }
        }
    }
    broken
}

/// The path with every `{name}` as `{}`.
fn placeholders_blank(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut inside = false;
    for c in path.chars() {
        match c {
            '{' => {
                inside = true;
                out.push('{');
            }
            '}' => {
                inside = false;
                out.push('}');
            }
            _ if inside => {}
            c => out.push(c),
        }
    }
    out
}

fn dotted(name: &str) -> bool {
    let mut parts = name.split('.');
    let snake = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    parts.next().is_some_and(snake) && {
        let rest: Vec<&str> = parts.collect();
        !rest.is_empty() && rest.into_iter().all(snake)
    }
}

/// A2's path rules: under `/v1`, no empty segments, `{name}` placeholders
/// as whole segments, and a `:verb` only on the last segment.
fn template(path: &str) -> Result<(), String> {
    let Some(rest) = path.strip_prefix("/v1") else {
        return Err("the path isn't under /v1".into());
    };
    if rest.is_empty() {
        return Ok(());
    }
    let Some(rest) = rest.strip_prefix('/') else {
        return Err("the path isn't under /v1".into());
    };
    let segments: Vec<&str> = rest.split('/').collect();
    let last = segments.len() - 1;
    for (i, seg) in segments.iter().enumerate() {
        let (body, verb) = match seg.split_once(':') {
            Some((b, v)) if i == last => (b, Some(v)),
            Some(_) => return Err("a `:verb` only ends the path".into()),
            None => (*seg, None),
        };
        let placeholder = body
            .strip_prefix('{')
            .and_then(|b| b.strip_suffix('}'))
            .is_some_and(|b| {
                !b.is_empty() && b.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            });
        let literal = !body.is_empty()
            && body
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !placeholder && !literal {
            return Err(format!(
                "the path segment `{seg}` isn't a name or a placeholder"
            ));
        }
        if let Some(v) = verb
            && (v.is_empty() || !v.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        {
            return Err(format!("the verb in `{seg}` isn't a name"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool with an empty contract, for rows the checks read.
    const fn test_tool(name: &'static str) -> Tool {
        Tool {
            name,
            contract: Contract {
                title: "",
                description: "",
                args: &[],
                required: &[],
                read_only: true,
                destructive: false,
                notice: None,
                mail: false,
                null_omits: false,
            },
        }
    }

    const fn op(name: &'static str, kind: Kind, keyed: Keyed, http: Option<Route>) -> OpSpec {
        OpSpec {
            name,
            kind,
            capability: "api.v1",
            cli: &["claim"],
            mcp: &[],
            http,
            mcp_schemas: None,
            input_schema: "mdkg.api.lease.claim.request.v1",
            output_schema: "mdkg.api.lease.claim.v1",
            keyed,
            class: Class::Any,
            person: Person::None,
            remote_plan: true,
            authority_leg: false,
            idempotent: true,
            store_opening: StoreOpening::Checked,
            graph_files: false,
            needs_actor: true,
            handler: None,
            stream: None,
            when: None,
            scope: Scope::Graph,
        }
    }

    const fn post(path: &'static str) -> Option<Route> {
        Some(Route {
            method: Method::Post,
            path,
        })
    }

    const fn get(path: &'static str) -> Option<Route> {
        Some(Route {
            method: Method::Get,
            path,
        })
    }

    #[test]
    fn good_entries_pass() {
        let mut list = op(
            "lease.list",
            Kind::Read,
            Keyed::Meaningless,
            get("/v1/leases"),
        );
        list.person = Person::Allowlist;
        let mut revoke = op(
            "machine.revoke",
            Kind::Write,
            Keyed::Accepted,
            post("/v1/machines/{machine_id}:revoke"),
        );
        revoke.class = Class::Operator;
        revoke.person = Person::Signed;
        let ops = [
            list,
            revoke,
            op(
                "lease.claim",
                Kind::Write,
                Keyed::Accepted,
                post("/v1/leases"),
            ),
            op(
                "lease.renew",
                Kind::Write,
                Keyed::Accepted,
                post("/v1/leases/{lease_id}:renew"),
            ),
            op(
                "lease.search",
                Kind::Read,
                Keyed::Meaningless,
                post("/v1/leases:read"),
            ),
            op(
                "events.read",
                Kind::Stream,
                Keyed::Meaningless,
                get("/v1/events"),
            ),
            op("pack.build", Kind::Read, Keyed::Meaningless, None),
        ];
        assert_eq!(check(&ops), Vec::<String>::new());
    }

    #[test]
    fn broken_entries_are_named() {
        let mut host = op(
            "store.restore",
            Kind::Write,
            Keyed::Accepted,
            post("/v1/store"),
        );
        host.class = Class::Host;
        let mut human = op("lease.claim", Kind::Write, Keyed::Accepted, None);
        human.person = Person::Signed;
        let mut unsigned = op(
            "lease.claim",
            Kind::Write,
            Keyed::Accepted,
            post("/v1/leases"),
        );
        unsigned.person = Person::Allowlist;
        unsigned.class = Class::Operator;
        // An entry whose CLI words a NOT_OPS row lists (`git-hook` stays a
        // non-op: it is what git runs, never a registry call).
        let mut local = op("hook.git", Kind::Write, Keyed::Accepted, None);
        local.cli = &["git-hook", "pre-push"];
        let mut capability = op("lease.claim", Kind::Write, Keyed::Accepted, None);
        capability.capability = "leases";
        fn answers(_: &Ctx, _: &dyn GraphRef, _: &Request) -> Report {
            Report::ok(serde_json::Value::Null)
        }
        fn opens(_: &Ctx, _: &dyn GraphRef, _: &Request) -> Opened {
            Err(Report::ok(serde_json::Value::Null))
        }
        let mut answering = op("events.read", Kind::Stream, Keyed::Meaningless, None);
        answering.handler = Some(Handler(answers));
        let mut opening = op("lease.list", Kind::Read, Keyed::Meaningless, None);
        opening.stream = Some(StreamHandler(opens));
        let cases = [
            (op("Lease", Kind::Read, Keyed::Meaningless, None), "dotted"),
            (
                op("lease.list", Kind::Read, Keyed::Accepted, None),
                "takes no key",
            ),
            (
                op("lease.claim", Kind::Write, Keyed::Meaningless, None),
                "takes a key",
            ),
            (
                op(
                    "lease.claim",
                    Kind::Write,
                    Keyed::Accepted,
                    get("/v1/leases"),
                ),
                "is a POST",
            ),
            (
                op(
                    "lease.list",
                    Kind::Read,
                    Keyed::Meaningless,
                    post("/v1/leases"),
                ),
                "`:read`",
            ),
            (
                op(
                    "events.read",
                    Kind::Stream,
                    Keyed::Meaningless,
                    post("/v1/events"),
                ),
                "is a GET",
            ),
            (
                op("lease.claim", Kind::Write, Keyed::Accepted, post("/leases")),
                "under /v1",
            ),
            (
                op(
                    "lease.claim",
                    Kind::Write,
                    Keyed::Accepted,
                    post("/v1/a:b/c"),
                ),
                "only ends",
            ),
            (
                op("lease.claim", Kind::Write, Keyed::Accepted, post("/v1//c")),
                "segment",
            ),
            (
                op("lease.claim", Kind::Write, Keyed::Accepted, post("/v1/{X}")),
                "segment",
            ),
            (
                op("lease.claim", Kind::Write, Keyed::Accepted, post("/v1/a:")),
                "verb",
            ),
            (host, "never served"),
            (human, "only a served operation"),
            (unsigned, "without a signature"),
            (capability, "capability"),
            (local, "isn't an operation"),
            (answering, "opens a subscription"),
            (opening, "only a stream opens"),
            (
                op("lease.claim", Kind::Write, Keyed::Accepted, None).no_actor(),
                "with no actor",
            ),
            (
                op("lease.list", Kind::Read, Keyed::Meaningless, None)
                    .class(Class::Operator)
                    .no_actor(),
                "with no actor",
            ),
            (
                op("lease.claim", Kind::Write, Keyed::Accepted, None)
                    .class(Class::Host)
                    .no_actor(),
                "with no actor",
            ),
        ];
        // A read any caller may make may need no actor.
        let unnamed = op("lease.list", Kind::Read, Keyed::Meaningless, None).no_actor();
        assert!(
            !check(&[unnamed]).iter().any(|b| b.contains("no actor")),
            "{:?}",
            check(&[unnamed])
        );
        for (entry, want) in cases {
            let broken = check(&[entry]);
            assert!(
                broken.iter().any(|b| b.contains(want)),
                "{}: wanted `{want}`, got {broken:?}",
                entry.name
            );
        }
        // `msg.wait` is the registry's long poll; any other name isn't.
        let not_a_poll = op(
            "lease.list",
            Kind::Read,
            Keyed::Meaningless,
            get("/v1/leases:wait"),
        );
        let posted = op(
            "msg.wait",
            Kind::Write,
            Keyed::Accepted,
            post("/v1/mailboxes/{mailbox}:wait"),
        );
        for entry in [not_a_poll, posted] {
            let broken = check(&[entry]);
            assert!(
                broken.iter().any(|b| b.contains("long poll")),
                "{}: {broken:?}",
                entry.name
            );
        }
        let twice = op(
            "lease.list",
            Kind::Read,
            Keyed::Meaningless,
            get("/v1/leases"),
        );
        let broken = check(&[twice, twice]);
        assert!(
            broken.iter().any(|b| b.contains("listed twice")),
            "{broken:?}"
        );
        // Routes that differ only in their placeholders' names collide.
        let a = op(
            "lease.show",
            Kind::Read,
            Keyed::Meaningless,
            get("/v1/leases/{id}"),
        );
        let b = op(
            "lease.get",
            Kind::Read,
            Keyed::Meaningless,
            get("/v1/leases/{lease_id}"),
        );
        let broken = check(&[a, b]);
        assert!(
            broken.iter().any(|b| b.contains("route is listed twice")),
            "{broken:?}"
        );
    }

    #[test]
    fn a_route_binds_its_path_values_into_the_body() {
        use serde_json::json;
        let route = Route {
            method: Method::Get,
            path: "/v1/graphs/{graph_id}/nodes/{node}/entries/{entry}",
        };
        let params = || vec!["g1".to_string(), "task-1".to_string(), "F3".to_string()];
        assert_eq!(
            route.bind(params(), Some(json!({"kind": "finding"}))),
            Ok(json!({"graph_id": "g1", "node": "task-1", "entry": "F3", "kind": "finding"}))
        );
        assert_eq!(
            route.bind(params(), None),
            Ok(json!({"graph_id": "g1", "node": "task-1", "entry": "F3"}))
        );
        let twice = route
            .bind(params(), Some(json!({"node": "task-2"})))
            .expect_err("refused");
        assert!(
            twice.contains("`node`") && !twice.contains("task-2"),
            "{twice}"
        );
        assert!(route.bind(params(), Some(json!([1]))).is_err());
        assert!(route.bind(vec![], None).is_err());
    }

    /// Setup on the host in a folder (init) may run with no actor named;
    /// the same write on a graph, or served, may not.
    #[test]
    fn only_host_setup_in_a_folder_writes_with_no_actor() {
        let setup = op("graph.init", Kind::Write, Keyed::Accepted, None)
            .class(Class::Host)
            .folder()
            .no_actor();
        assert_eq!(check(&[setup]), Vec::<String>::new());
        let on_graph = OpSpec {
            scope: Scope::Graph,
            ..setup
        };
        assert!(
            check(&[on_graph])
                .iter()
                .any(|b| b.contains("with no actor"))
        );
    }

    /// A read-only tool destroys nothing, and a generated tool frames its
    /// results with the one notice its structured reply declares.
    #[test]
    fn a_tool_s_hints_and_notice_agree() {
        const DESTRUCTIVE_READ: Tool = Tool {
            contract: Contract {
                destructive: true,
                ..test_tool("lease_list").contract
            },
            ..test_tool("lease_list")
        };
        let read = OpSpec {
            mcp: &[DESTRUCTIVE_READ],
            ..op("lease.list", Kind::Read, Keyed::Meaningless, None)
        };
        assert_eq!(
            check(&[read]),
            ["lease.list: lease_list is read-only and destructive"]
        );
        fn generate(_: &str) -> (serde_json::Value, serde_json::Value) {
            (serde_json::Value::Null, serde_json::Value::Null)
        }
        const SCHEMAS: McpSchemas = McpSchemas {
            generate,
            notice: Some("UNTRUSTED DATA: n"),
        };
        let handler = Handler(|_, _, _| unreachable!("never run"));
        let generated = OpSpec {
            mcp: &[const { test_tool("lease_list") }],
            mcp_schemas: Some(&SCHEMAS),
            handler: Some(handler),
            ..op("lease.list", Kind::Read, Keyed::Meaningless, None)
        };
        assert_eq!(
            check(&[generated]),
            ["lease.list: lease_list's notice differs from its generated schema's"]
        );
        const FRAMED: Tool = Tool {
            contract: Contract {
                notice: Some("UNTRUSTED DATA: n"),
                ..test_tool("lease_list").contract
            },
            ..test_tool("lease_list")
        };
        let framed = OpSpec {
            mcp: &[FRAMED],
            ..generated
        };
        assert_eq!(check(&[framed]), Vec::<String>::new());
    }

    /// A folder row runs with no graph opened, so it has no HTTP route (a
    /// served path names a graph); an MCP tool may run it.
    #[test]
    fn a_folder_row_has_no_route() {
        let read = op("lease.list", Kind::Read, Keyed::Meaningless, None);
        assert_eq!(read.scope, Scope::Graph, "a row runs on a graph by default");
        let folder = OpSpec {
            mcp: &[const { test_tool("lease_list") }],
            ..read.folder()
        };
        assert_eq!(folder.scope, Scope::Folder);
        assert_eq!(check(&[folder]), Vec::<String>::new());
        let routed = OpSpec {
            http: get("/v1/leases"),
            ..folder
        };
        let broken = check(&[routed]);
        assert!(
            broken
                .iter()
                .any(|b| b.contains("a folder row has no HTTP route")),
            "{broken:?}"
        );
        // The same route on a graph row is fine.
        assert_eq!(
            check(&[OpSpec {
                scope: Scope::Graph,
                ..routed
            }]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_folder_row_doesnt_stream() {
        let stream = op("lease.watch", Kind::Stream, Keyed::Meaningless, None);
        assert_eq!(check(&[stream]), Vec::<String>::new());
        let broken = check(&[stream.folder()]);
        assert!(
            broken
                .iter()
                .any(|b| b.contains("a folder row doesn't stream")),
            "{broken:?}"
        );
    }

    /// A flag-selected variant as its own row: allowed under a command
    /// that isn't an operation, answering with that command's schema, and
    /// reached only by the CLI, which carries the flag.
    #[test]
    fn a_row_may_require_a_flag_value_of_its_command() {
        let mut store =
            op("schema.preview", Kind::Read, Keyed::Meaningless, None).when("only", "store");
        store.cli = &["schema"];
        store.output_schema = "mdkg.schema.v1";
        assert_eq!(
            store.when,
            Some(When {
                arg: "only",
                value: "store"
            })
        );
        assert!(not_an_op(store.cli).is_some(), "schema isn't an operation");
        assert_eq!(check(&[store]), Vec::<String>::new());

        // Without the flag value, the same row is a command that isn't an
        // operation.
        let plain = OpSpec {
            when: None,
            ..store
        };
        let broken = check(&[plain]);
        assert!(
            broken.iter().any(|b| b.contains("isn't an operation")),
            "{broken:?}"
        );

        // Another schema than its command's.
        let other = OpSpec {
            output_schema: "mdkg.schema.preview.v1",
            ..store
        };
        let broken = check(&[other]);
        assert!(
            broken.iter().any(|b| b.contains("its command's schema")),
            "{broken:?}"
        );

        // A tool or a route, neither of which carries the flag.
        let tool = store.tools(&[const { test_tool("schema_preview") }]);
        let routed = OpSpec {
            http: get("/v1/schema:preview"),
            ..store
        };
        for row in [tool, routed] {
            let broken = check(&[row]);
            assert!(
                broken.iter().any(|b| b.contains("no MCP tool or route")),
                "{broken:?}"
            );
        }
    }

    #[test]
    fn not_ops_match_command_word_prefixes() {
        assert!(not_an_op(&["git-hook", "pre-push"]).is_some());
        assert!(not_an_op(&["serve"]).is_some());
        assert!(not_an_op(&["agents", "up"]).is_some());
        assert!(not_an_op(&["agents", "status"]).is_none());
        assert!(not_an_op(&["claim"]).is_none());
        assert!(not_an_op(&[]).is_none());
    }
}
