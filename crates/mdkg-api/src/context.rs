//! Session context (`context.show`, `context.pin`, `context.unpin`,
//! `context.prune`, `context.render`): the rulings and working practices in
//! force, as an explicit, ordered list of pinned committed nodes in the
//! project config's `context.session`, never a selection by status, person or
//! tag, and never the local ledger.
//!
//! ```json
//! "context": {"session": {
//!   "max_bytes": 8192,
//!   "agents_md_max_bytes": 20480,
//!   "warn_bytes": 16384,
//!   "command": "mdkg",
//!   "pins": [
//!     {"id": "dec-…", "by": "human:alice", "since": "2026-11-24", "permanent": true},
//!     {"id": "dec-…", "by": "human:alice", "since": "2026-11-24", "until": "2026-11-25"},
//!     {"id": "rule-…", "by": "orchestrator", "since": "2026-11-20", "permanent": true}
//!   ]}}
//! ```
//!
//! - Each pin carries who pinned it, the day it did, a required lifetime
//!   (`until` day UTC, in force through that day, or `permanent`), optional
//!   `scopes` (default `["global"]`, omitted when default), and optional
//!   `priority` (`safety` or `normal`, omitted when `normal`).
//! - `max_bytes` (default [`DEFAULT_MAX_BYTES`] = 8192) bounds the rendered
//!   session-context block so `context.show` stays `in_process()`-pure.
//!   `agents_md_max_bytes` (default [`DEFAULT_AGENTS_MD_MAX_BYTES`] = 20480)
//!   bounds the complete encoded `AGENTS.md` (including CRLF and outside user
//!   prose), and `warn_bytes` (default `min(16384, agents_md_max_bytes * 4/5)`)
//!   emits a `context.near_limit` warning. Only `pin` refuses oversize (when
//!   `projections.agents_md` is active); `render`/`unpin`/`prune` warn without
//!   underflow.
//! - `pin`, `unpin`, and `prune` commit `.mdkg/config.json` and any generated
//!   `.mdkg/context/*.md` files atomically in one expected-base commit through
//!   [`crate::config::set`], then project `AGENTS.md` locally when active.
//! - `render --check` stays strictly `in_process()` (zero store/lease writes).
//!   `render` repairs `.mdkg/context/*.md` (including inside a graph checkout,
//!   where `AGENTS.md` returns `skipped`) and rewrites `AGENTS.md` between
//!   existing markers in regular checkouts.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::resolve::qualified_legacy;
use mdkg_graph::{GraphError, Index, IndexNode};
use mdkg_session::projection::{Projections, block_span};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::set::projection::Edit;
use crate::config::set::{At, Change, Computed, SetData};
use crate::doctor::{Check, Status, check};
use crate::{Call, Report};

mod render;
mod scoped;

pub use render::{RenderData, RenderRequest};
use render::{agents_block, render, render_of, render_selected, warn_total, warnings};
pub(crate) use render::{doctor_check, render_op};
pub(crate) use scoped::is_generated_doc;
pub use scoped::{GENERATED_MARKER, PruneRequest};

/// The config key.
pub const KEY: &str = "context";

/// The rendered session-context block's size limit when the config names none:
/// room for about forty lines. Kept strictly as the block cap so
/// `context.show` stays `in_process()`-pure and legacy configs keep their
/// exact semantics.
pub const DEFAULT_MAX_BYTES: u64 = 8192;

/// Default cap on the complete encoded `AGENTS.md` file (including CRLF and
/// user-authored prose outside markers).
pub const DEFAULT_AGENTS_MD_MAX_BYTES: u64 = 20 * 1024;

/// Default whole-file `AGENTS.md` warning threshold ceiling (16 KiB).
pub const DEFAULT_WARN_BYTES: u64 = 16 * 1024;

/// The largest byte limit a config may set.
const MAX_LIMIT: u64 = 1 << 20;

/// The smallest: room for the header, command hint, and the line that counts
/// the lines left out, whatever the command's name.
const MIN_LIMIT: u64 = 1024;

/// The markers of AGENTS.md's session-context block.
pub const BLOCK_START: &str = "<!-- mdkg:context:start -->";
pub const BLOCK_END: &str = "<!-- mdkg:context:end -->";

/// The heading of an AGENTS.md the block creates.
const NEW_AGENTS_HEADING: &str = "# Agent guide";

const DAY_MS: u64 = 86_400_000;

fn global() -> Vec<String> {
    vec!["global".into()]
}

fn is_default_scopes(scopes: &[String]) -> bool {
    scopes.len() == 1 && scopes[0] == "global"
}

fn is_normal_priority(priority: &Priority) -> bool {
    *priority == Priority::Normal
}

/// Pin render priority (`safety` renders ahead of `normal`).
/// Assigning `Safety` is restricted to human rulings (`by: human:<name>`
/// recorded by a coordinator outside turns with `--ruling`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Safety,
    #[default]
    Normal,
}

fn valid_scope_segment(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && !name.ends_with('.')
        && name.len() <= 200
        && !name.contains("..")
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

pub(crate) fn valid_scope(scope: &str) -> bool {
    if matches!(scope, "global" | "orchestrator") {
        return true;
    }
    let Some((kind, name)) = scope.split_once(':') else {
        return false;
    };
    match kind {
        "repo" => valid_scope_segment(name),
        "tag" => name.len() <= 200 && name.split(':').all(valid_scope_segment),
        "task" => valid_scope_segment(name) && node_id(name),
        _ => false,
    }
}

fn check_scopes(scopes: &[String]) -> Result<(), GraphError> {
    if scopes.is_empty() || scopes.iter().any(|s| !valid_scope(s)) {
        return Err(refused(
            Code::UsageBadValue,
            "expected global, orchestrator, repo:<name>, tag:<tag>, or task:<id>",
        ));
    }
    Ok(())
}

fn canonical_scopes(scopes: &[String]) -> Vec<String> {
    scopes
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// One pin, as the config holds it. Legacy unscoped normal pins serialize
/// byte-identically because default `scopes` (`["global"]`) and `priority`
/// (`normal`) are omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    /// The pinned node's id, in this graph.
    pub id: String,
    /// Who pinned it: a person (`human:<name>`) or an agent.
    pub by: String,
    /// The day it was pinned, `YYYY-MM-DD` (UTC).
    pub since: String,
    /// The last day it's in force, `YYYY-MM-DD` (UTC); absent for a
    /// permanent pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// In force until it's unpinned.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub permanent: bool,
    /// Visibility scopes (`global`, `orchestrator`, `repo:<name>`,
    /// `tag:<tag>`, `task:<id>`); omitted on disk when `["global"]`.
    #[serde(default = "global", skip_serializing_if = "is_default_scopes")]
    pub scopes: Vec<String>,
    /// Render priority (`safety` before `normal`); omitted on disk when
    /// `normal`.
    #[serde(default, skip_serializing_if = "is_normal_priority")]
    pub priority: Priority,
}

/// `context.session`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Session {
    /// The rendered block's size limit in bytes (default [`DEFAULT_MAX_BYTES`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// The complete encoded `AGENTS.md` size limit in bytes, including user
    /// prose and line endings (default [`DEFAULT_AGENTS_MD_MAX_BYTES`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_md_max_bytes: Option<u64>,
    /// Warn (`context.near_limit`) when complete `AGENTS.md` exceeds this many
    /// bytes (default `min(16384, agents_md_max_bytes * 4 / 5)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_bytes: Option<u64>,
    /// Optional committed repository identifier for `repo:<name>` scope
    /// matching (never derived from clone directory basename).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The program the render's commands name (default `mdkg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The pins, in the order they're rendered.
    #[serde(default)]
    pub pins: Vec<Pin>,
}

impl Session {
    fn max_bytes(&self) -> u64 {
        self.max_bytes.unwrap_or(DEFAULT_MAX_BYTES)
    }

    fn agents_md_max_bytes(&self) -> u64 {
        self.agents_md_max_bytes
            .unwrap_or(DEFAULT_AGENTS_MD_MAX_BYTES)
    }

    fn effective_warn_bytes(&self) -> u64 {
        let cap = self.agents_md_max_bytes();
        self.warn_bytes
            .unwrap_or_else(|| DEFAULT_WARN_BYTES.min(cap * 4 / 5))
    }

    fn command(&self) -> &str {
        self.command
            .as_deref()
            .unwrap_or(mdkg_format::program::DEFAULT)
    }
}

/// `context`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    session: Option<Value>,
}

fn invalid(message: impl Into<String>) -> GraphError {
    GraphError::failure(Code::ConfigInvalid, message).at(crate::config::set::CONFIG, None)
}

/// Whether a `config set` or `unset` of the key `parts` reaches the pins:
/// `context`, `context.session`, or anything in `context.session.pins`.
/// `max_bytes`, `agents_md_max_bytes`, `warn_bytes`, `repo`, and `command`
/// stay settable.
pub(crate) fn reaches_pins(parts: &[String]) -> bool {
    parts.first().is_some_and(|p| p == KEY)
        && match parts.get(1).map(String::as_str) {
            None => true,
            Some("session") => parts.get(2).is_none_or(|p| p == "pins"),
            Some(_) => false,
        }
}

/// `config set`'s refusal of a key [`reaches_pins`].
pub(crate) fn pins_by_command() -> GraphError {
    GraphError::usage(
        Code::ContextPinsByCommand,
        format!(
            "the session context's pins change only through `{BIN} context pin`, `{BIN} \
             context unpin`, and `{BIN} context prune`, which check each one; nothing was written"
        ),
    )
    .with_hint(
        "context.session.max_bytes, agents_md_max_bytes, warn_bytes, repo, and command stay \
         settable here",
    )
}

/// The config's `context.session`, checked: `None` when it has none. The
/// project config is the one layer read.
pub(crate) fn session(config: &Value) -> Result<Option<Session>, GraphError> {
    let Some(section) = config.get(KEY) else {
        return Ok(None);
    };
    let section: Section =
        serde_json::from_value(section.clone()).map_err(|e| invalid(format!("context: {e}")))?;
    let Some(session) = section.session else {
        return Ok(None);
    };
    let session: Session =
        serde_json::from_value(session).map_err(|e| invalid(format!("context.session: {e}")))?;
    if let Some(max) = session.max_bytes
        && !(MIN_LIMIT..=MAX_LIMIT).contains(&max)
    {
        return Err(invalid(format!(
            "context.session.max_bytes must be from {MIN_LIMIT} to {MAX_LIMIT}"
        )));
    }
    if let Some(max) = session.agents_md_max_bytes
        && !(MIN_LIMIT..=MAX_LIMIT).contains(&max)
    {
        return Err(invalid(format!(
            "context.session.agents_md_max_bytes must be from {MIN_LIMIT} to {MAX_LIMIT}"
        )));
    }
    let agents_cap = session.agents_md_max_bytes();
    if let Some(warn) = session.warn_bytes
        && (warn == 0 || warn > agents_cap)
    {
        return Err(invalid(format!(
            "context.session.warn_bytes must be from 1 to {agents_cap} \
             (context.session.agents_md_max_bytes)"
        )));
    }
    if let Some(repo) = &session.repo
        && !valid_scope(&format!("repo:{repo}"))
    {
        return Err(invalid(
            "context.session.repo must be a valid repo scope name (lowercase ASCII, digits, \
             `-`, `_`, `.`, no `..`)",
        ));
    }
    if let Some(command) = &session.command
        && !program_name(command)
    {
        return Err(invalid(
            "context.session.command must be a program name: letters, digits, `.`, `_` and `-`",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (i, pin) in session.pins.iter().enumerate() {
        let at = |what: &str| invalid(format!("context.session.pins[{i}]: {what}"));
        check_scopes(&pin.scopes).map_err(|e| at(&e.diagnostic.message))?;
        if !node_id(&pin.id) {
            return Err(at("id must be a node id of this graph"));
        }
        if !seen.insert(pin.id.as_str()) {
            return Err(at("the node is pinned twice"));
        }
        if !by_name(&pin.by) {
            return Err(at("by must be `human:<name>` or an agent's name"));
        }
        if pin.priority == Priority::Safety && !mdkg_format::actor::has_person_prefix(&pin.by) {
            return Err(at(
                "priority `safety` is restricted to human rulings (`by: human:<name>`)",
            ));
        }
        if day(&pin.since).is_none() {
            return Err(at("since must be a date, YYYY-MM-DD"));
        }
        match (&pin.until, pin.permanent) {
            (Some(until), false) if day(until).is_some() => {}
            (Some(_), false) => return Err(at("until must be a date, YYYY-MM-DD")),
            (None, true) => {}
            _ => return Err(at("a pin has exactly one lifetime: until or permanent")),
        }
    }
    Ok(Some(session))
}

fn program_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A node id as a pin holds it: lowercase, no workspace or graph prefix.
fn node_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && s.contains('-')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// `human:<name>` or an agent's name: lowercase, no spaces.
fn by_name(s: &str) -> bool {
    let name = s.strip_prefix("human:").unwrap_or(s);
    !name.is_empty()
        && s.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// The day a `YYYY-MM-DD` date names, in days since 1970-01-01.
fn day(date: &str) -> Option<i64> {
    if !mdkg_format::node::is_calendar_date(date) {
        return None;
    }
    let num = |r: std::ops::Range<usize>| date[r].parse::<u32>().ok();
    Some(mdkg_format::time::days_from_civil(
        i64::from(num(0..4)?),
        num(5..7)?,
        num(8..10)?,
    ))
}

/// The UTC day of `now_ms`.
fn today(now_ms: u64) -> i64 {
    i64::try_from(now_ms / DAY_MS).unwrap_or(i64::MAX)
}

fn date(day: i64) -> String {
    let (y, m, d) = mdkg_format::time::civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whether `pin` is in force on `today`: permanent, or through its
/// `until` day (inclusive UTC).
fn in_force(pin: &Pin, today: i64) -> bool {
    pin.permanent
        || pin
            .until
            .as_deref()
            .and_then(day)
            .is_some_and(|u| today <= u)
}

/// What a pin is, on a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Rendered.
    InForce,
    /// Past its `until` day: not rendered.
    Expired,
    /// Its node is missing, not accepted, or superseded: a warning line.
    Stale,
    /// In force, but left out to keep the render within its limit.
    LeftOut,
}

/// One configured pin, as the render judged it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Judged {
    pub pin: Pin,
    pub state: State,
    /// `rulings` (by a `human:*`) or `working_practices`.
    pub heading: String,
    /// The node's title; null for a missing node.
    pub title: Option<String>,
    /// Why a stale pin is stale: `missing`, `not accepted` or `superseded`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<String>,
}

/// The render of a session.
#[derive(Debug, Clone)]
struct Render {
    size_warning: Option<Diagnostic>,
    agents_md_max_bytes: u64,
    warn_bytes: u64,
    text: String,
    pins: Vec<Judged>,
    max_bytes: u64,
    left_out: Vec<String>,
}

impl Render {
    fn with(&self, state: State) -> impl Iterator<Item = &Judged> {
        self.pins.iter().filter(move |j| j.state == state)
    }
}

fn empty_render() -> Render {
    Render {
        size_warning: None,
        agents_md_max_bytes: DEFAULT_AGENTS_MD_MAX_BYTES,
        warn_bytes: DEFAULT_WARN_BYTES,
        text: String::new(),
        pins: Vec::new(),
        max_bytes: DEFAULT_MAX_BYTES,
        left_out: Vec::new(),
    }
}

/// The committed graph a read or a change starts from: the config and the
/// nodes at one commit, read from git's objects alone. No file is read and
/// no link followed, so no other graph's files and no uncommitted edit come
/// in; neither does the work only this clone keeps.
struct Snapshot {
    top: PathBuf,
    /// In checkout mode, the checkout owning the committed graph (the
    /// registered graph worktree when one is registered, else `top`).
    graph_checkout: PathBuf,
    /// Present only in checkout mode when a registered graph worktree owns the
    /// committed graph (pinned by planning-time directory identities).
    registered_graph: Option<scoped::RegisteredCheckout>,
    graph_ref: Option<String>,
    commit: String,
    config: Value,
    index: Index,
    /// The names committed agent definitions give as their `reports_to`:
    /// the agents that coordinate others.
    coordinators: BTreeSet<String>,
    /// The graph's folder, as a path from its checkout's top (empty at
    /// the top).
    graph_root: String,
}

/// The committed coordinator set (`reports_to`) at `at.commit`, read in
/// process at the exact commit a locked mutation mutates.
fn coordinators_at(at: &At<'_>) -> Result<BTreeSet<String>, GraphError> {
    mdkg_graph::graphref::config_agents_at_dir(
        at.top,
        at.commit,
        at.graph_root,
        mdkg_graph::committed::DEFAULT_DIR,
    )
    .map(|a| a.agents.reports_to)
    .map_err(|e| crate::leases::graph::graph_error(e.code, e.message))
}

/// The nodes of the graph at `graph_root` in `top`'s repository, at
/// `commit`.
fn index_at(top: &Path, commit: &str, graph_root: &str, dir: &str) -> Result<Index, GraphError> {
    Ok(mdkg_graph::committed::load_at_dir(top, commit, graph_root, dir)?.index)
}

fn tip_config(top: &Path, commit: &str) -> Result<Option<Value>, GraphError> {
    use mdkg_graph::committed::{DEFAULT_DIR, config_file_if_present_dir};
    config_file_if_present_dir(top, commit, "", DEFAULT_DIR)?
        .map(|file| {
            serde_json::from_slice(&file.bytes).map_err(|e| {
                GraphError::failure(
                    Code::ConfigUnreadable,
                    format!("config is not valid JSON: {e}"),
                )
                .at(crate::config::set::CONFIG, None)
            })
        })
        .transpose()
}

/// The call's committed graph: at the tip a tip-bound call reads, else at
/// the graph authority of the call's checkout (the graph ref's tip, or the
/// graph checkout's HEAD). `None` when no graph is committed there.
fn snapshot(call: &Call) -> Result<Option<Snapshot>, GraphError> {
    if let Some(tip) = call.tip() {
        let (top, commit) = (tip.top(), tip.commit());
        let dir = mdkg_graph::committed::DEFAULT_DIR;
        let Some(config) = tip_config(top, commit)? else {
            return Ok(None);
        };
        return Ok(Some(Snapshot {
            top: top.into(),
            graph_checkout: top.into(),
            registered_graph: None,
            graph_ref: None,
            commit: commit.into(),
            config,
            index: index_at(top, commit, "", dir)?,
            coordinators: BTreeSet::new(),
            graph_root: String::new(),
        }));
    }
    let root = call.folder();
    // Ref mode: a bound graph's root is its cache; the checkout finds the
    // graph ref.
    let folder = crate::leases::graph::for_root(root)
        .map_or_else(|| root.to_path_buf(), |mode| mode.checkout.clone());
    snapshot_at(&folder)
}

/// [`snapshot`] at the graph authority of the checkout `folder` is in.
fn snapshot_at(folder: &Path) -> Result<Option<Snapshot>, GraphError> {
    let found = mdkg_session::orchestration::authority_graph_agents_checked(folder)
        .map_err(mdkg_session::RunError::into_graph_error)?;
    let Some(found) = found else {
        return Ok(None);
    };
    let registered_graph =
        scoped::registered_checkout_for_source(&found.top, &found.authority.source)?;
    let graph_checkout = registered_graph
        .as_ref()
        .map_or_else(|| found.top.clone(), |reg| reg.top.clone());
    let index = index_at(
        &found.top,
        &found.authority.commit,
        &found.graph_root,
        &found.dir,
    )?;
    Ok(Some(Snapshot {
        top: found.top,
        graph_checkout,
        registered_graph,
        graph_ref: found.authority.graph_ref,
        commit: found.authority.commit,
        config: found.authority.config,
        index,
        coordinators: found.authority.agents.reports_to,
        graph_root: found.graph_root,
    }))
}

/// `read` with no git process allowed: a repository whose objects or refs
/// this build can't read in-process (refs kept in a reftable) fails the
/// read instead of starting `git`.
fn in_process<T>(read: impl FnOnce() -> Result<T, GraphError>) -> Result<T, GraphError> {
    mdkg_git::children::without_spawn(read).map_err(|e| {
        GraphError::failure(
            Code::IoGitFailed,
            format!("the session context is read in-process, and this repository needs git for it: {e}"),
        )
        .with_hint("the session context's read starts no process; read the config's context.session in the graph checkout")
    })?
}

fn node<'a>(index: &'a Index, id: &str) -> Option<&'a IndexNode> {
    index.nodes.iter().find(|n| n.id == id)
}

/// Why the node `id` can't stand as context: missing, a decision not
/// accepted, or named by an accepted decision's `supersedes`.
fn stale(index: &Index, id: &str) -> Option<&'static str> {
    let Some(node) = node(index, id) else {
        return Some("missing");
    };
    if node.status.as_deref() == Some("superseded") {
        return Some("superseded");
    }
    let named = |n: &IndexNode| {
        n.attributes
            .get("supersedes")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s == node.id || node.legacy_id.as_deref() == Some(s))
            && matches!(n.status.as_deref(), Some("accepted" | "superseded"))
    };
    if index.nodes.iter().any(named) {
        Some("superseded")
    } else if node.node_type == "dec" && node.status.as_deref().is_some_and(|s| s != "accepted") {
        Some("not accepted")
    } else {
        None
    }
}

/// `context show`'s request: optional repeatable/comma-separated scopes to
/// include alongside `global`.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    #[serde(default, deserialize_with = "crate::records::comma_list")]
    pub scope: Vec<String>,
}

/// The session context.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ShowData {
    /// Whether the config has `context.session`; without it there is no
    /// render.
    pub configured: bool,
    /// The render, exactly as AGENTS.md's session-context block holds it
    /// (or the scoped selection when `--scope` is given); empty when
    /// unconfigured.
    pub text: String,
    /// The block size limit (`max_bytes`), in bytes.
    pub max_bytes: u64,
    /// Configured (or matching) pins, in order, as judged today.
    pub pins: Vec<Judged>,
}

/// `context.show`: the session context of the call's graph, read from its
/// committed objects in-process; it opens no store, writes nothing and
/// starts nothing.
pub(crate) fn show(call: &Call, req: &ShowRequest) -> Report<ShowData> {
    let shown = in_process(|| {
        if !req.scope.is_empty() {
            check_scopes(&req.scope)?;
        }
        let Some(snapshot) = snapshot(call)? else {
            return Ok(None);
        };
        if req.scope.is_empty() {
            return render_of(&snapshot, call.clock().now_ms);
        }
        let Some(session) = session(&snapshot.config)? else {
            return Ok(None);
        };
        let mut scopes = canonical_scopes(&req.scope);
        if !scopes.iter().any(|s| s == "global") {
            scopes.push("global".into());
        }
        let mut result = render_selected(
            &snapshot.index,
            &session,
            today(call.clock().now_ms),
            &scopes,
            None,
        );
        result.pins.retain(|j| j.state != State::Expired);
        Ok(Some(result))
    });
    match shown {
        Ok(None) => Report::ok(ShowData {
            configured: false,
            text: String::new(),
            max_bytes: DEFAULT_MAX_BYTES,
            pins: Vec::new(),
        }),
        Ok(Some(render)) => {
            let mut report = Report::ok(ShowData {
                configured: true,
                text: render.text.clone(),
                max_bytes: render.max_bytes,
                pins: render.pins.clone(),
            });
            report.diagnostics = warnings(&render);
            report
        }
        Err(e) => crate::op::failed(e),
    }
}

/// Derive canonical scope set for a node pack from committed graph/workspace
/// metadata only (NEVER from clone directory basename and NEVER from
/// uncommitted working-tree edits): `global`, `repo:<session.repo>`,
/// `repo:<graph_id>`, plus (when the seed exists in the committed graph)
/// `task:<seed.id>`, optional `task:<seed.legacy_id>`, `repo:<seed.ws>`, and
/// every `tag:<tag>` on the committed `seed`.
pub(crate) fn pack_scopes(
    seed: Option<&IndexNode>,
    session: &Session,
    config: &Value,
) -> Vec<String> {
    let mut scopes = BTreeSet::new();
    scopes.insert("global".to_owned());
    if let Some(repo) = &session.repo {
        let candidate = format!("repo:{}", repo.to_ascii_lowercase());
        if valid_scope(&candidate) {
            scopes.insert(candidate);
        }
    }
    if let Some(graph_id) = config.get("graph_id").and_then(Value::as_str) {
        let candidate = format!("repo:{}", graph_id.to_ascii_lowercase());
        if valid_scope(&candidate) {
            scopes.insert(candidate);
        }
    }
    if let Some(seed) = seed {
        scopes.insert(format!("task:{}", seed.id));
        if let Some(legacy) = &seed.legacy_id {
            let candidate = format!("task:{}", legacy.to_ascii_lowercase());
            if valid_scope(&candidate) {
                scopes.insert(candidate);
            }
        }
        let ws = format!("repo:{}", seed.ws.to_ascii_lowercase());
        if valid_scope(&ws) {
            scopes.insert(ws);
        }
        for tag in &seed.tags {
            let candidate = format!("tag:{}", tag.to_ascii_lowercase());
            if valid_scope(&candidate) {
                scopes.insert(candidate);
            }
        }
    }
    scopes.into_iter().collect()
}

/// Matching deduplicated non-expired session context pins for a node-scoped
/// pack, read strictly in-process from the committed graph authority (both
/// config and seed metadata) before pack token budgeting.
pub(crate) fn for_pack(call: &Call, seed: &IndexNode) -> Result<Option<String>, GraphError> {
    in_process(|| {
        // A standalone graph has no committed pins. Node packs still work there.
        if call.graph()?.store.is_none() {
            return Ok(None);
        }
        let folder = crate::leases::graph::for_root(call.folder())
            .map_or_else(|| call.folder().to_owned(), |m| m.checkout.clone());
        let Some(found) = mdkg_session::orchestration::authority_graph_checked(&folder)
            .map_err(mdkg_session::RunError::into_graph_error)?
        else {
            return Ok(None);
        };
        let Some(session) = session(&found.authority.config)? else {
            return Ok(None);
        };
        let now = today(call.clock().now_ms);
        if !session.pins.iter().any(|p| in_force(p, now)) {
            return Ok(None);
        }
        let index = index_at(
            &found.top,
            &found.authority.commit,
            &found.graph_root,
            &found.dir,
        )?;
        let committed_seed = index
            .nodes
            .iter()
            .find(|n| n.qid == seed.qid)
            .or_else(|| index.nodes.iter().find(|n| n.id == seed.id));
        let scopes = pack_scopes(committed_seed, &session, &found.authority.config);
        if !session
            .pins
            .iter()
            .any(|p| in_force(p, now) && p.scopes.iter().any(|s| scopes.contains(s)))
        {
            return Ok(None);
        }
        Ok(Some(
            render_selected(&index, &session, now, &scopes, None).text,
        ))
    })
}

/// `context pin`'s request.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinRequest {
    /// Visibility scopes (repeatable or comma-separated); defaults to `["global"]`.
    #[serde(default = "global", deserialize_with = "crate::records::comma_list")]
    pub scope: Vec<String>,
    /// Render priority (`safety` or `normal`); `safety` requires human/ruled
    /// authority.
    #[serde(default)]
    pub priority: Priority,
    /// The node to pin: its id (or a unique id prefix) in this graph.
    pub id: String,
    /// Who pins it: a person (`human:<name>`) or an agent.
    pub by: String,
    /// The last day it's in force, `YYYY-MM-DD` (UTC).
    #[serde(default)]
    pub until: Option<String>,
    /// In force until it's unpinned.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub permanent: bool,
    /// With `by` a person's: their words, as they gave them. A coordinator
    /// records a person's ruling outside every agent's turn; the words go
    /// in the commit's message.
    #[serde(default)]
    pub ruling: Option<String>,
}

impl Default for PinRequest {
    fn default() -> Self {
        Self {
            scope: global(),
            priority: Priority::default(),
            id: String::new(),
            by: String::new(),
            until: None,
            permanent: false,
            ruling: None,
        }
    }
}

/// `context unpin`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnpinRequest {
    /// The pinned node: its id, or a prefix only one pin's id has.
    pub id: String,
    /// For a pin by a person: their words, as they gave them. Their
    /// coordinator removes it, outside every agent's turn; the words go in
    /// the commit's message.
    #[serde(default)]
    pub ruling: Option<String>,
}

/// AGENTS.md's session-context block after a change.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentsMd {
    /// The file, as a path from the checkout's top.
    pub path: String,
    /// `created`, `updated`, `unchanged`, or `skipped` (not written: see
    /// `reason`).
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A pin, unpin, or prune result.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ChangeData {
    /// The pin as the config now holds it (pin), or as it held it (unpin);
    /// null for a prune or an unpin no pin answers to.
    pub pin: Option<Pin>,
    /// The config change, as `config set` reports it; null when nothing was
    /// committed.
    pub config: Option<SetData>,
    /// The render after the change, at the newest committed config.
    pub text: String,
    /// AGENTS.md's block; null when the AGENTS.md projection is off.
    pub agents_md: Option<AgentsMd>,
}

/// A change worked out on a committed config.
struct Worked {
    /// The new `context` value.
    value: Value,
    pin: Option<Pin>,
    /// The pin a pin replaced, when it differed.
    replaced: Option<Pin>,
    /// Whether the session differs from the committed one.
    changed: bool,
}

fn refused(code: Code, message: impl Into<String>) -> GraphError {
    GraphError::usage(code, format!("{}; nothing was written", message.into()))
}

/// The pin a request asks for, checked before anything is read: valid scopes,
/// one lifetime, an `until` not past, a node of this graph named by id.
fn requested(req: &PinRequest, today: i64) -> Result<(), GraphError> {
    check_scopes(&req.scope)?;
    let id = req.id.trim();
    // A `:` only as a workspace-qualified legacy id's (`aux:task-1`).
    let qualified = qualified_legacy(&id.to_lowercase()).is_some();
    if id.is_empty()
        || (id.contains(':') && !qualified)
        || id.contains(['/', '\\'])
        || id.chars().any(char::is_whitespace)
    {
        return Err(refused(
            Code::ContextForeignPin,
            "a pin names a node of this graph by its id",
        )
        .with_hint("give the node's id, as `show` prints it"));
    }
    if !by_name(&req.by) {
        return Err(GraphError::usage(
            Code::UsageBadValue,
            "--by must be `human:<name>` or an agent's name (lowercase); nothing was written",
        ));
    }
    if req.priority == Priority::Safety && !mdkg_format::actor::has_person_prefix(&req.by) {
        return Err(refused(
            Code::ContextNotRuled,
            "safety priority is reserved for human rulings (--by human:<name>)",
        )
        .with_hint(format!(
            "a coordinator pins a safety ruling outside turns with `{BIN} context pin <id> \
             --by human:<name> --priority safety --ruling \"<their words>\" ...`"
        )));
    }
    match (&req.until, req.permanent) {
        (Some(_), true) | (None, false) => Err(refused(
            Code::ContextNoLifetime,
            "a pin needs exactly one lifetime, --until <date> or --permanent",
        )
        .with_hint("a budget or a night's authority takes --until; a standing rule --permanent")),
        (Some(until), false) => match day(until) {
            None => Err(GraphError::usage(
                Code::UsageBadValue,
                "--until must be a date, YYYY-MM-DD; nothing was written",
            )),
            Some(u) if u < today => Err(refused(
                Code::ContextPastUntil,
                format!(
                    "--until {until} has already passed (today is {})",
                    date(today)
                ),
            )),
            Some(_) => Ok(()),
        },
        (None, true) => Ok(()),
    }
}

/// The node a pin request names, in `index`: by id or a unique id
/// prefix, never by title.
fn resolve<'a>(index: &'a Index, handle: &str) -> Result<&'a IndexNode, GraphError> {
    use mdkg_graph::resolve::Resolution;
    use mdkg_index::resolve::{handle_error, resolve_handle};
    let handle = handle.trim().to_lowercase();
    let foreign = || {
        refused(
            Code::ContextForeignPin,
            format!("no node of this graph has the id {handle}"),
        )
        .with_hint("a pin names a committed node of this graph, by its id")
    };
    match resolve_handle(index, &handle, None) {
        Resolution::Ok(qid) => {
            let node = index.get(&qid).ok_or_else(foreign)?;
            let legacy = node.legacy_id.as_deref().map(str::to_lowercase);
            // By id, prefix or legacy id (in its workspace, when qualified),
            // never by title.
            let by_legacy = match qualified_legacy(&handle) {
                Some((ws, id)) => {
                    node.ws == ws && (legacy.as_deref() == Some(id) || node.qid == handle)
                }
                None => legacy.as_deref() == Some(handle.as_str()),
            };
            if node.id.starts_with(&handle) || by_legacy {
                Ok(node)
            } else {
                Err(foreign())
            }
        }
        Resolution::Missing(_) => Err(foreign()),
        other => Err(handle_error(index, "id", &handle, &other, None)),
    }
}

/// `pin` worked out on the committed config `config`, whose nodes are
/// `index`.
fn pinned(
    index: &Index,
    config: &Value,
    req: &PinRequest,
    today: i64,
    agents_folder: Option<&Path>,
) -> Result<Worked, GraphError> {
    let before = session(config)?.unwrap_or_default();
    let mut session = before.clone();
    let node = resolve(index, &req.id)?;
    if let Some(why) = stale(index, &node.id) {
        return Err(refused(
            Code::ContextStalePin,
            format!("{} is {why}, so it can't stand as context", node.id),
        ));
    }
    let pin = Pin {
        id: node.id.clone(),
        by: req.by.clone(),
        since: date(today),
        until: req.until.clone().filter(|_| !req.permanent),
        permanent: req.permanent,
        scopes: canonical_scopes(&req.scope),
        priority: req.priority,
    };
    // The same pin again (comparing canonical scopes and priority as well as
    // by/until/permanent) keeps its day; any other change replaces it in place.
    let mut replaced = None;
    let pin = match session.pins.iter_mut().find(|p| p.id == pin.id) {
        Some(p)
            if canonical_scopes(&p.scopes) == pin.scopes
                && p.priority == pin.priority
                && p.by == pin.by
                && p.until == pin.until
                && p.permanent == pin.permanent =>
        {
            p.clone()
        }
        Some(p) => {
            replaced = Some(std::mem::replace(p, pin.clone()));
            pin
        }
        None => {
            session.pins.push(pin.clone());
            pin
        }
    };
    let render = render(index, &session, today);
    if !render.left_out.is_empty() {
        return Err(refused(
            Code::ContextOverLimit,
            format!(
                "the pins in force would take the session context over its {} bytes",
                render.max_bytes
            ),
        )
        .with_hint("unpin something first, scope pins, or raise context.session.max_bytes"));
    }
    if let Some(folder) = agents_folder {
        let old = agents_text(folder)?;
        let new = agents_block(old.as_deref(), &render.text, false)?;
        if new.len() as u64 > render.agents_md_max_bytes {
            return Err(refused(
                Code::ContextOverLimit,
                format!(
                    "{AGENTS_MD} would be {} bytes, exceeding agents_md_max_bytes ({})",
                    new.len(),
                    render.agents_md_max_bytes
                ),
            )
            .with_hint(
                "scope non-global pins, trim user prose, or raise \
                 context.session.agents_md_max_bytes",
            ));
        }
    }
    Ok(Worked {
        changed: session != before || config.pointer("/context/session").is_none(),
        value: json!({ "session": session }),
        pin: Some(pin),
        replaced,
    })
}

/// `unpin` worked out on the committed config: a pin no longer there
/// changes nothing, so a retry after a change committed finds it done.
fn unpinned(config: &Value, req: &UnpinRequest) -> Result<Worked, GraphError> {
    let unchanged = || Worked {
        value: config.get(KEY).cloned().unwrap_or(Value::Null),
        pin: None,
        replaced: None,
        changed: false,
    };
    let Some(mut session) = session(config)? else {
        return Ok(unchanged());
    };
    let id = req.id.trim().to_lowercase();
    let at = match session.pins.iter().position(|p| p.id == id) {
        Some(i) => i,
        None => {
            let found: Vec<usize> = (0..session.pins.len())
                .filter(|&i| !id.is_empty() && session.pins[i].id.starts_with(&id))
                .collect();
            match found.as_slice() {
                [i] => *i,
                [] => return Ok(unchanged()),
                _ => {
                    return Err(GraphError::usage(
                        Code::UsageInvalidArguments,
                        format!("{id} is the start of more than one pin's id; nothing was written"),
                    ));
                }
            }
        }
    };
    let pin = session.pins.remove(at);
    Ok(Worked {
        value: json!({ "session": session }),
        pin: Some(pin),
        replaced: None,
        changed: true,
    })
}

fn projections(config: &Value) -> Projections {
    Projections::from_config(config).unwrap_or_else(|_| Projections::none())
}

/// The actor a change runs as: the call's, else the checkout folder's
/// name, as `config set` names it.
fn actor_of(call: &Call) -> Result<String, GraphError> {
    if let Some(actor) = call.actor().filter(|a| !a.trim().is_empty()) {
        return Ok(actor.to_owned());
    }
    let top = mdkg_git::checked_worktree(call.folder())
        .map_err(|e| {
            GraphError::failure(Code::IoGitFailed, format!("can't check the checkout: {e}"))
        })?
        .top;
    Ok(top
        .file_name()
        .map_or_else(|| "agent".into(), |n| n.to_string_lossy().into_owned()))
}

/// A pin `by` a person stands as their ruling (Rulings), so it's pinned
/// or unpinned as `entry decide --for` records one: by a coordinator (an
/// agent that committed definitions name as their `reports_to`), outside
/// every agent's turn, with the person's words. No command runs as a
/// person (`human:*` actors are refused), so that's the only way in.
fn ruled(
    call: &Call,
    actor: &str,
    by: &str,
    ruling: Option<&str>,
    coordinators: &BTreeSet<String>,
) -> Result<(), GraphError> {
    if !mdkg_format::actor::has_person_prefix(by) {
        return Ok(());
    }
    let not_ruled = |why: &str| {
        refused(
            Code::ContextNotRuled,
            format!("a pin by {by} stands as their ruling, and {why}"),
        )
        .with_hint(format!(
            "their coordinator pins or unpins it, outside any turn, with their words: `{BIN} \
             context pin <id> --by {by} --ruling \"<their words>\" ...` or `{BIN} context \
             unpin <id> --ruling \"<their words>\"`; an agent's own practice pins --by itself"
        ))
    };
    if !coordinators.contains(actor) {
        return Err(not_ruled(
            "the actor coordinates no agent the graph commits",
        ));
    }
    if normalize_ruling(ruling).is_none() {
        return Err(not_ruled("it needs their words (--ruling)"));
    }
    crate::mail::actor::outside_turns(call, actor)
        .map_err(|_| not_ruled("it's changed only outside every agent's turn"))
}

/// Normalize a person's ruling to one non-empty line (mapping control chars
/// and Unicode line/paragraph separators to spaces, then trimming). Returns
/// `None` if absent or blank after normalization, so control-only inputs can
/// never satisfy `ruled()` or emit blank `Ruling` trailers.
fn normalize_ruling(ruling: Option<&str>) -> Option<String> {
    let raw = ruling?;
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = sanitized.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// A `Ruling` commit trailer when a person's normalized words are non-empty.
fn ruling_trailers(ruling: Option<&str>) -> Vec<(String, String)> {
    normalize_ruling(ruling)
        .into_iter()
        .map(|words| ("Ruling".to_owned(), words))
        .collect()
}

/// Sanitize an untrusted token for inclusion in a single-line commit subject.
fn single_line_token(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// `context.pin`: pins a committed node of this graph with one lifetime,
/// atomically commits `.mdkg/config.json` + `.mdkg/context/*.md` through
/// `config set`'s writer, and rewrites AGENTS.md's block. Every check runs
/// on the committed graph before anything is opened, so a refusal writes
/// nothing, the coordinator store included.
pub(crate) fn pin(call: &Call, req: &PinRequest) -> Report<ChangeData> {
    let today = today(call.clock().now_ms);
    let checked = (|| {
        requested(req, today)?;
        let actor = actor_of(call)?;
        crate::actor::check_actor(&actor)?;
        let snapshot = committed_graph(call)?;
        ruled(
            call,
            &actor,
            &req.by,
            req.ruling.as_deref(),
            &snapshot.coordinators,
        )?;
        Ok((actor, snapshot))
    })();
    let (actor, snapshot) = match checked {
        Ok(checked) => checked,
        Err(e) => return crate::op::failed(e),
    };
    // A person's pin is replaced only as it would be unpinned: checked on
    // the committed graph first, and again under the config's lease at the
    // locked tip's coordinator set.
    let work =
        |index: &Index, config: &Value, coordinators: &BTreeSet<String>, folder: Option<&Path>| {
            ruled(call, &actor, &req.by, req.ruling.as_deref(), coordinators)?;
            let worked = pinned(index, config, req, today, folder)?;
            if let Some(old) = &worked.replaced {
                ruled(call, &actor, &old.by, req.ruling.as_deref(), coordinators)?;
            }
            Ok(worked)
        };
    let message = format!("context pin {} --by {}", req.id.trim(), req.by);
    changed(
        call,
        &snapshot,
        message,
        ruling_trailers(req.ruling.as_deref()),
        today,
        work,
    )
}

/// `context.unpin`: removes a pin, commits `.mdkg/config.json` +
/// `.mdkg/context/*.md` atomically through `config set`'s writer, and
/// rewrites AGENTS.md's block (warning without refusing if oversize). A pin
/// already gone is a warning, and the block is still rewritten; a refusal
/// writes nothing.
pub(crate) fn unpin(call: &Call, req: &UnpinRequest) -> Report<ChangeData> {
    let today = today(call.clock().now_ms);
    let checked = (|| {
        let actor = actor_of(call)?;
        crate::actor::check_actor(&actor)?;
        Ok((actor, committed_graph(call)?))
    })();
    let (actor, snapshot) = match checked {
        Ok(checked) => checked,
        Err(e) => return crate::op::failed(e),
    };
    // A person's pin is removed as it was pinned: checked on the committed
    // graph first, and again under the config's lease at the locked tip's
    // coordinator set.
    let work =
        |_: &Index, config: &Value, coordinators: &BTreeSet<String>, folder: Option<&Path>| {
            let worked = unpinned(config, req)?;
            if let Some(pin) = &worked.pin {
                ruled(call, &actor, &pin.by, req.ruling.as_deref(), coordinators)?;
            }
            if let Some(folder) = folder {
                agents_block(agents_text(folder)?.as_deref(), "", false)?;
            }
            Ok(worked)
        };
    let message = format!("context unpin {}", single_line_token(&req.id));
    let mut report = changed(
        call,
        &snapshot,
        message,
        ruling_trailers(req.ruling.as_deref()),
        today,
        work,
    );
    if report.data.as_ref().is_some_and(|d| d.pin.is_none()) {
        report.diagnostics.push(
            Diagnostic::warning(
                Code::ContextNotPinned,
                format!("no pin names {}; nothing to unpin", req.id.trim()),
            )
            .with_hint(format!("`{BIN} context show --json` lists the pins")),
        );
    }
    report
}

/// `context.prune`: removes expired, accepted-superseded, and missing pins
/// while honoring `ruled()` on `human:*` pins.
pub(crate) fn prune_op(call: &Call, req: &PruneRequest) -> Report<ChangeData> {
    match scoped::prune(call, req) {
        Ok(report) => report,
        Err(e) => crate::op::failed(e),
    }
}

/// The committed graph of a change's folder; refused when there's none.
fn committed_graph(call: &Call) -> Result<Snapshot, GraphError> {
    snapshot_at(call.folder())?.ok_or_else(|| {
        GraphError::usage(
            Code::ConfigMissing,
            "no graph is committed here, so there's no session context to change; nothing was \
             written",
        )
    })
}

/// The change `work` worked out on the committed graph `snapshot`, every
/// refusal (the AGENTS.md block's and scoped docs' included) before anything
/// is opened; then `.mdkg/config.json` + `.mdkg/context/*.md` committed
/// atomically through `config set`'s writer; then AGENTS.md's block,
/// projected separately under `block_lock`.
fn changed(
    call: &Call,
    snapshot: &Snapshot,
    message: String,
    trailers: Vec<(String, String)>,
    now: i64,
    work: impl Fn(&Index, &Value, &BTreeSet<String>, Option<&Path>) -> Result<Worked, GraphError>,
) -> Report<ChangeData> {
    let checked = |index: &Index,
                   config: &Value,
                   coordinators: &BTreeSet<String>,
                   graph_root: &str|
     -> Result<(Worked, Option<Target>), GraphError> {
        let target = block_target(call, config, graph_root)?;
        let folder = target
            .as_ref()
            .filter(|t| t.skipped.is_none())
            .map(|t| t.folder.as_path());
        Ok((work(index, config, coordinators, folder)?, target))
    };
    let preview = (|| {
        let (worked, target) = checked(
            &snapshot.index,
            &snapshot.config,
            &snapshot.coordinators,
            &snapshot.graph_root,
        )?;
        let mut preview_cfg = snapshot.config.clone();
        if let Some(obj) = preview_cfg.as_object_mut() {
            if worked.value.is_null() {
                obj.remove(KEY);
            } else {
                obj.insert(KEY.to_owned(), worked.value.clone());
            }
        }
        let preview_session = session(&preview_cfg)?;
        let at = At {
            top: &snapshot.top,
            commit: &snapshot.commit,
            graph_root: &snapshot.graph_root,
        };
        let working = if snapshot.graph_ref.is_none() {
            Some(agents_folder(
                &snapshot.graph_checkout,
                &snapshot.graph_root,
            )?)
        } else {
            None
        };
        let doc_edits = scoped::edits(
            &at,
            working.as_deref(),
            &snapshot.index,
            preview_session.as_ref(),
            now,
            false,
        )?;
        Ok((worked, target, doc_edits))
    })();
    let (worked, mut target, preview_docs) = match preview {
        Ok(preview) => preview,
        Err(e) => return crate::op::failed(e),
    };
    let mut diagnostics = Vec::new();
    let mut pin = worked.pin;
    let mut config = None;
    if worked.changed || preview_docs.iter().any(|e| e.commit) {
        let cell = RefCell::new(None);
        let value = |at: &At<'_>, config: &Value| {
            let index = index_at(
                at.top,
                at.commit,
                at.graph_root,
                mdkg_graph::committed::DEFAULT_DIR,
            )?;
            let coordinators = coordinators_at(at)?;
            let (worked, target) = checked(&index, config, &coordinators, at.graph_root)?;
            *cell.borrow_mut() = Some((worked.pin, target));
            Ok(worked.value)
        };
        let files = |at: &At<'_>, repo: &crate::leases::repo::Repo, config: &Value| {
            let session = session(config)?;
            let index = index_at(
                at.top,
                at.commit,
                at.graph_root,
                mdkg_graph::committed::DEFAULT_DIR,
            )?;
            let working = repo.mode.is_none().then_some(repo.root.as_path());
            scoped::edits(at, working, &index, session.as_ref(), now, false)
        };
        let computed = Computed {
            message,
            trailers,
            meta: None,
            exact_parent: false,
            value: Some(&value),
            files: Some(&files),
        };
        let set = crate::leases::graph::with_native_writer(&call.inputs, || {
            crate::config::set::run(call, KEY, &Change::Compute(&computed), false)
        });
        diagnostics = set.diagnostics;
        let (Some(data), None) = (set.data, set.failure) else {
            return Report {
                data: None,
                diagnostics,
                failure: set.failure,
                busy: set.busy,
            };
        };
        if let Some((computed_pin, computed_target)) = cell.into_inner() {
            pin = computed_pin;
            target = computed_target;
        }
        config = data.commit.is_some().then_some(data);
    }
    let projected =
        project(call, target).map_err(|e| match config.as_ref().and_then(|c| c.commit.as_ref()) {
            Some(commit) => e.with_hint(format!(
                "the config change is committed ({commit}); `{BIN} context show` reads it, and \
                 `{BIN} context render` rewrites {AGENTS_MD}"
            )),
            None => e,
        });
    let (render, agents_md) = match projected {
        Ok(projected) => projected,
        Err(e) => {
            let mut report = crate::op::failed(e);
            diagnostics.append(&mut report.diagnostics);
            report.diagnostics = diagnostics;
            return report;
        }
    };
    diagnostics.extend(warnings(&render));
    let mut report = Report::ok(ChangeData {
        pin,
        config,
        text: render.text,
        agents_md,
    });
    report.diagnostics = diagnostics;
    report
}

/// The checkout whose AGENTS.md carries the block: the caller's, when its
/// folder is in this repository (an agent's worktree, run with `--root`
/// on the graph checkout), else the call's folder's.
fn agents_top(call: &Call) -> Result<PathBuf, GraphError> {
    let checkout = |dir: &Path| mdkg_git::checked_worktree(dir).ok();
    let folder = checkout(call.folder()).ok_or_else(|| {
        GraphError::failure(
            Code::IoGitFailed,
            "the call's folder isn't in a git checkout",
        )
    })?;
    let same = |a: &Path, b: &Path| {
        std::fs::canonicalize(a)
            .ok()
            .is_some_and(|a| std::fs::canonicalize(b).ok() == Some(a))
    };
    let caller = call
        .caller()
        .and_then(|c| c.cwd.as_deref())
        .and_then(checkout)
        .filter(|c| same(&c.common, &folder.common));
    Ok(caller.map_or(folder.top, |c| c.top))
}

/// AGENTS.md's text with its session-context block holding `inner`: the
/// block replaced in place, or added after a blank line at the end; every
/// other byte kept. An absent or empty AGENTS.md gets a heading first.
/// `Err` for a broken or doubled block.
fn with_block(old: Option<&str>, inner: &str) -> Result<String, ()> {
    let text = old.unwrap_or_default();
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let block = format!("{BLOCK_START}\n{inner}{BLOCK_END}\n").replace('\n', eol);
    Ok(match block_span(text, BLOCK_START, BLOCK_END)? {
        Some((s, e)) => format!("{}{block}{}", &text[..s], &text[e..]),
        None if text.is_empty() => format!("{NEW_AGENTS_HEADING}{eol}{eol}{block}"),
        None => {
            let gap = if text.ends_with(&format!("{eol}{eol}")) {
                ""
            } else if text.ends_with('\n') {
                eol
            } else {
                &format!("{eol}{eol}")
            };
            format!("{text}{gap}{block}")
        }
    })
}

/// The block inside AGENTS.md's text, line endings as written by `\n`:
/// `Ok(None)` when it has none.
fn block_in(text: &str) -> Result<Option<String>, ()> {
    Ok(block_span(text, BLOCK_START, BLOCK_END)?.map(|(s, e)| {
        let block = text[s..e].replace("\r\n", "\n");
        let inner = block.trim_start_matches(BLOCK_START);
        let inner = inner.strip_prefix('\n').unwrap_or(inner);
        inner
            .trim_end()
            .strip_suffix(BLOCK_END)
            .unwrap_or(inner)
            .to_owned()
    }))
}

fn bad_block(path: &str) -> GraphError {
    GraphError::conflict(
        Code::ContextBadBlock,
        format!("{path} has a broken or doubled mdkg:context block"),
    )
    .with_hint("keep one start and one end marker, start first, or remove both; then pin again")
}

/// Where a change's block goes: AGENTS.md in [`agents_top`]'s checkout.
struct Target {
    /// Checkout root (for `block_lock`).
    top: PathBuf,
    /// Graph folder inside the checkout (`top.join(graph_root)`).
    folder: PathBuf,
    /// Path relative to the checkout top (`AGENTS.md` or `<graph_root>/AGENTS.md`).
    path: String,
    /// Why it isn't written, when it isn't.
    skipped: Option<String>,
}

const AGENTS_MD: &str = "AGENTS.md";

/// Where to validate and project the block for a config change.
/// `None` when the config's AGENTS.md projection is off. The shared graph
/// checkout is left alone: only graph files change there.
fn block_target(
    call: &Call,
    config: &Value,
    graph_root: &str,
) -> Result<Option<Target>, GraphError> {
    if !projections(config).agents_md() {
        return Ok(None);
    }
    let top = agents_top(call)?;
    let skipped = skip_graph_checkout(&top);
    let folder = agents_folder(&top, graph_root)?;
    let path = Path::new(graph_root)
        .join(AGENTS_MD)
        .to_string_lossy()
        .into_owned();
    Ok(Some(Target {
        top,
        folder,
        path,
        skipped,
    }))
}

fn skip_graph_checkout(top: &Path) -> Option<String> {
    match mdkg_session::install::worktree::is_graph_checkout(top) {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "this is the graph checkout; run from your own checkout (with --root) to rewrite \
             its AGENTS.md, or read `{BIN} context show`"
        )),
        Err(e) => Some(format!(
            "can't tell whether this is the graph checkout, so its AGENTS.md is left alone: {}",
            e.message
        )),
    }
}

fn agents_folder(top: &Path, graph_root: &str) -> Result<PathBuf, GraphError> {
    crate::record::edits::refuse_linked_folders(
        top,
        &Path::new(graph_root).join(AGENTS_MD).to_string_lossy(),
    )?;
    Ok(top.join(graph_root))
}

/// AGENTS.md's text at `folder`: `None` when there's none; refused when it
/// isn't a regular file.
fn agents_text(folder: &Path) -> Result<Option<String>, GraphError> {
    let path = folder.join(AGENTS_MD);
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => std::fs::read_to_string(&path).map(Some).map_err(|e| {
            GraphError::failure(Code::IoWriteFailed, format!("can't read {AGENTS_MD}: {e}"))
        }),
        Ok(_) => Err(GraphError::usage(
            Code::IoWriteFailed,
            format!("{AGENTS_MD} isn't a regular file; nothing was written"),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(GraphError::failure(
            Code::IoWriteFailed,
            format!("can't read {AGENTS_MD}: {e}"),
        )),
    }
}

/// The lock a checkout's block is rewritten under, in its git folder:
/// held from reading the newest committed config to the write, so of two
/// changes the block ends at the later one's config.
fn block_lock(top: &Path) -> Result<std::fs::File, GraphError> {
    let failed = |e: &dyn std::fmt::Display| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("can't lock {AGENTS_MD}'s block: {e}"),
        )
    };
    let checkout = mdkg_git::checked_worktree(top).map_err(|e| failed(&e))?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(checkout.git_dir.join("mdkg-context.lock"))
        .map_err(|e| failed(&e))?;
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes context writes in this checkout"
    )]
    file.lock().map_err(|e| failed(&e))?;
    Ok(file)
}

/// The newest committed render, and AGENTS.md's block rewritten from it
/// in place, uncommitted, as `install` writes its own block.
fn project(call: &Call, target: Option<Target>) -> Result<(Render, Option<AgentsMd>), GraphError> {
    let _lock = match &target {
        Some(Target {
            top, skipped: None, ..
        }) => Some(block_lock(top)?),
        _ => None,
    };
    let snapshot = committed_graph(call)?;
    let Some(mut render) = render_of(&snapshot, call.clock().now_ms)? else {
        return Ok((empty_render(), None));
    };
    let Some(target) = target else {
        return Ok((render, None));
    };
    if let Some(reason) = target.skipped {
        let skipped = AgentsMd {
            path: target.path,
            action: "skipped".into(),
            reason: Some(reason),
        };
        return Ok((render, Some(skipped)));
    }
    let old = agents_text(&target.folder)?;
    let new = agents_block(old.as_deref(), &render.text, false)?;
    warn_total(&mut render, new.len());
    let action = match &old {
        Some(o) if *o == new => "unchanged",
        Some(_) => "updated",
        None => "created",
    };
    if action != "unchanged" {
        crate::record::edits::atomic_write(&target.folder.join(AGENTS_MD), new.as_bytes())
            .map_err(|e| {
                GraphError::failure(Code::IoWriteFailed, format!("can't write {AGENTS_MD}: {e}"))
            })?;
    }
    let written = AgentsMd {
        path: target.path,
        action: action.into(),
        reason: None,
    };
    Ok((render, Some(written)))
}

#[cfg(test)]
mod tests;
