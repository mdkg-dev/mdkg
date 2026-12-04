//! Session context (`context.show`, `context.pin`, `context.unpin`,
//! `context.render`): the rulings and working practices in force, as an
//! explicit, ordered list of pinned committed nodes in the project config's
//! `context.session`, never a selection by status, person or tag, and never
//! the local ledger
//! (dec-01a20f4f-ec3f-7417-9b29-3dfd6d5e4f3d).
//!
//! ```json
//! "context": {"session": {
//!   "max_bytes": 8192,
//!   "command": "mdkg",
//!   "pins": [
//!     {"id": "dec-…", "by": "human:alice", "since": "2026-11-24", "permanent": true},
//!     {"id": "dec-…", "by": "human:alice", "since": "2026-11-24", "until": "2026-11-25"},
//!     {"id": "rule-…", "by": "orchestrator", "since": "2026-11-20", "permanent": true}
//!   ]}}
//! ```
//!
//! - Each pin carries who pinned it, the day it did, and a required
//!   lifetime: an `until` day (UTC, in force through that day) or
//!   `permanent`. There's no default lifetime.
//! - The render has two headings: Rulings (pins `by` a `human:*`) and
//!   Working practices (the rest), one line per pin in force: since, node
//!   id, lifetime, title. An expired pin isn't rendered. A pin whose node
//!   is missing, a decision not accepted, or superseded renders as a
//!   stale-pin warning line, and `doctor` fails on it.
//! - `max_bytes` (default [`DEFAULT_MAX_BYTES`]) bounds the render: a pin
//!   that would go over it is refused, and a read over it leaves whole
//!   pins out and names them, never cutting a line.
//! - `pin` and `unpin` change the config through `config set`'s one writer
//!   ([`crate::config::set`]), and rewrite AGENTS.md's session-context
//!   block in the same operation, when the AGENTS.md projection is on.
//! - `render` writes that block on demand, only between the markers
//!   AGENTS.md already has, and `render --check` only compares.
//!
//! A config with no `context.session` renders nothing and leaves AGENTS.md
//! alone. Pins resolve only against the graph's own committed nodes: the
//! project config is the only layer read, and a node of another graph, or
//! one only this clone has, can't be pinned.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{GraphError, Index, IndexNode};
use mdkg_session::projection::{Projections, block_span};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::set::{At, Change, Computed, SetData};
use crate::doctor::{Check, Status, check};
use crate::{Call, Report};

/// The config key.
pub const KEY: &str = "context";

/// The render's size limit when the config names none: room for about
/// forty lines.
pub const DEFAULT_MAX_BYTES: u64 = 8192;

/// The largest `max_bytes` a config may set.
const MAX_LIMIT: u64 = 1 << 20;

/// The smallest: room for the header and the line that counts the lines
/// left out, whatever the command's name.
const MIN_LIMIT: u64 = 1024;

/// The markers of AGENTS.md's session-context block.
pub const BLOCK_START: &str = "<!-- mdkg:context:start -->";
pub const BLOCK_END: &str = "<!-- mdkg:context:end -->";

/// The heading of an AGENTS.md the block creates.
const NEW_AGENTS_HEADING: &str = "# Agent guide";

const DAY_MS: u64 = 86_400_000;

/// One pin, as the config holds it.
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
}

/// `context.session`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Session {
    /// The render's size limit in bytes (default [`DEFAULT_MAX_BYTES`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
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
/// `max_bytes` and `command` stay settable.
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
            "the session context's pins change only through `{BIN} context pin` and `{BIN} \
             context unpin`, which check each one; nothing was written"
        ),
    )
    .with_hint("context.session.max_bytes and context.session.command stay settable here")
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
        if !node_id(&pin.id) {
            return Err(at("id must be a node id of this graph"));
        }
        if !seen.insert(pin.id.as_str()) {
            return Err(at("the node is pinned twice"));
        }
        if !by_name(&pin.by) {
            return Err(at("by must be `human:<name>` or an agent's name"));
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
/// `until` day.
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
    text: String,
    pins: Vec<Judged>,
    max_bytes: u64,
}

impl Render {
    fn with(&self, state: State) -> impl Iterator<Item = &Judged> {
        self.pins.iter().filter(move |j| j.state == state)
    }
}

/// The committed graph a read or a change starts from: the config and the
/// nodes at one commit, read from git's objects alone. No file is read and
/// no link followed, so no other graph's files and no uncommitted edit come
/// in; neither does the work only this clone keeps.
struct Snapshot {
    config: Value,
    index: Index,
    /// The names committed agent definitions give as their `reports_to`:
    /// the agents that coordinate others.
    coordinators: BTreeSet<String>,
    /// The graph's folder, as a path from its checkout's top (empty at
    /// the top).
    graph_root: String,
}

/// The nodes of the graph at `graph_root` in `top`'s repository, at
/// `commit`.
fn index_at(top: &Path, commit: &str, graph_root: &str, dir: &str) -> Result<Index, GraphError> {
    Ok(mdkg_graph::committed::load_at_dir(top, commit, graph_root, dir)?.index)
}

/// The call's committed graph: at the tip a tip-bound call reads, else at
/// the graph authority of the call's checkout (the graph ref's tip, or the
/// graph checkout's HEAD). `None` when no graph is committed there.
fn snapshot(call: &Call) -> Result<Option<Snapshot>, GraphError> {
    if let Some(tip) = call.tip() {
        let (top, commit) = (tip.top(), tip.commit());
        let dir = mdkg_graph::committed::DEFAULT_DIR;
        let Some(file) = mdkg_graph::committed::config_file_if_present_dir(top, commit, "", dir)?
        else {
            return Ok(None);
        };
        let config = serde_json::from_slice(&file.bytes).map_err(|e| {
            GraphError::failure(
                Code::ConfigUnreadable,
                format!("config is not valid JSON: {e}"),
            )
            .at(crate::config::set::CONFIG, None)
        })?;
        return Ok(Some(Snapshot {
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
    let index = index_at(
        &found.top,
        &found.authority.commit,
        &found.graph_root,
        &found.dir,
    )?;
    Ok(Some(Snapshot {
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
    match node.status.as_deref() {
        Some("superseded") => return Some("superseded"),
        Some(s) if node.node_type == "dec" && s != "accepted" => return Some("not accepted"),
        _ => {}
    }
    let named = |n: &IndexNode| {
        n.attributes
            .get("supersedes")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s == node.id || node.legacy_id.as_deref() == Some(s))
            && matches!(n.status.as_deref(), Some("accepted" | "superseded"))
    };
    index.nodes.iter().any(named).then_some("superseded")
}

/// A title as one line of the block: no line breaks or control
/// characters, and no comment marker that could close the block.
fn one_line(title: &str) -> String {
    title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .replace("<!--", "<\\!--")
        .replace("-->", "--\\>")
}

fn lifetime(pin: &Pin) -> String {
    match &pin.until {
        Some(until) if !pin.permanent => format!("until {until}"),
        _ => "permanent".to_owned(),
    }
}

/// The text of `pins` (judged), with those in force and `shown` drawn.
fn text(session: &Session, pins: &[Judged], shown: &[bool]) -> String {
    let cmd = session.command();
    let mut out = format!(
        "## Session context\n\nThe rulings and working practices in force, one line each: since · \
         node id · until or permanent · title. Pinned with `{cmd} context pin`; live read: \
         `{cmd} context show`; a line's node: `{cmd} show <node id>`.\n"
    );
    let drawn: Vec<&Judged> = pins
        .iter()
        .zip(shown)
        .filter(|(j, s)| **s && j.state == State::InForce)
        .map(|(j, _)| j)
        .collect();
    for (heading, key) in [
        ("Rulings", "rulings"),
        ("Working practices", "working_practices"),
    ] {
        let lines: Vec<&&Judged> = drawn.iter().filter(|j| j.heading == key).collect();
        if lines.is_empty() {
            continue;
        }
        out.push_str(&format!("\n### {heading}\n\n"));
        for j in lines {
            out.push_str(&format!(
                "- {} · {} · {} · {}\n",
                j.pin.since,
                j.pin.id,
                lifetime(&j.pin),
                one_line(j.title.as_deref().unwrap_or_default())
            ));
        }
    }
    let stale: Vec<&Judged> = pins
        .iter()
        .zip(shown)
        .filter(|(j, s)| **s && j.state == State::Stale)
        .map(|(j, _)| j)
        .collect();
    if !stale.is_empty() {
        out.push_str(&format!(
            "\n### Stale pins\n\nNot in force; `{cmd} doctor` fails until each is unpinned.\n\n"
        ));
        for j in &stale {
            out.push_str(&format!(
                "- {} · {} · {}: `{cmd} context unpin {}`\n",
                j.pin.since,
                j.pin.id,
                j.stale.as_deref().unwrap_or_default(),
                j.pin.id
            ));
        }
    }
    if drawn.is_empty() && stale.is_empty() {
        out.push_str("\nNo pins are in force.\n");
    }
    out
}

/// The line that says `left` lines were left out of a render.
fn left_out(session: &Session, left: usize) -> String {
    if left == 0 {
        return String::new();
    }
    format!(
        "\n{left} line(s) left out to stay within {} bytes; `{} context show --json` lists every \
         pin.\n",
        session.max_bytes(),
        session.command()
    )
}

/// The session's render on `today`: each pin judged, and the lines (pins
/// in force, then stale pins) drawn in order while the text stays within
/// the limit, the line saying how many were left out included; the rest
/// are left out whole. An expired pin isn't drawn, stale or not.
fn render(index: &Index, session: &Session, today: i64) -> Render {
    let mut pins: Vec<Judged> = session
        .pins
        .iter()
        .map(|pin| {
            let found = node(index, &pin.id);
            let why = stale(index, &pin.id);
            Judged {
                pin: pin.clone(),
                state: if !in_force(pin, today) {
                    State::Expired
                } else if why.is_some() {
                    State::Stale
                } else {
                    State::InForce
                },
                heading: if pin.by.starts_with("human:") {
                    "rulings"
                } else {
                    "working_practices"
                }
                .to_owned(),
                title: found.map(|n| n.title.clone()),
                stale: why.map(str::to_owned),
            }
        })
        .collect();
    let max = session.max_bytes();
    let drawn = |j: &Judged| matches!(j.state, State::InForce | State::Stale);
    let mut shown: Vec<bool> = pins.iter().map(drawn).collect();
    let fits = |text: &str, left: usize| (text.len() + left_out(session, left).len()) as u64 <= max;
    if !fits(&text(session, &pins, &shown), 0) {
        // Room for the line that names how many were left out, at most
        // all of them; a limit is never below the header and that line.
        let room = pins.len();
        shown = vec![false; pins.len()];
        for i in 0..pins.len() {
            if !drawn(&pins[i]) {
                continue;
            }
            shown[i] = true;
            if !fits(&text(session, &pins, &shown), room) {
                shown[i] = false;
            }
        }
        for (j, s) in pins.iter_mut().zip(&shown) {
            if !s && j.state == State::InForce {
                j.state = State::LeftOut;
            }
        }
    }
    let left = pins
        .iter()
        .zip(&shown)
        .filter(|(j, s)| !**s && matches!(j.state, State::Stale | State::LeftOut))
        .count();
    let mut out = text(session, &pins, &shown);
    out.push_str(&left_out(session, left));
    Render {
        text: out,
        pins,
        max_bytes: max,
    }
}

/// The render of a committed graph on the day of `now_ms`: `None` when
/// its config has no `context.session`.
fn render_of(snapshot: &Snapshot, now_ms: u64) -> Result<Option<Render>, GraphError> {
    let Some(session) = session(&snapshot.config)? else {
        return Ok(None);
    };
    Ok(Some(render(&snapshot.index, &session, today(now_ms))))
}

/// A render's warnings: each stale pin, and the pins left out.
fn warnings(render: &Render) -> Vec<Diagnostic> {
    let mut out: Vec<Diagnostic> = render
        .with(State::Stale)
        .map(|j| {
            Diagnostic::warning(
                Code::ContextStalePin,
                format!(
                    "the pin of {} is stale: its node is {}",
                    j.pin.id,
                    j.stale.as_deref().unwrap_or_default()
                ),
            )
            .with_hint(format!("`{BIN} context unpin {}` removes it", j.pin.id))
        })
        .collect();
    let left: Vec<&str> = render
        .with(State::LeftOut)
        .map(|j| j.pin.id.as_str())
        .collect();
    if !left.is_empty() {
        out.push(
            Diagnostic::warning(
                Code::ContextLeftOut,
                format!(
                    "{} pin(s) left out to stay within {} bytes: {}",
                    left.len(),
                    render.max_bytes,
                    left.join(", ")
                ),
            )
            .with_hint("unpin something, or raise context.session.max_bytes"),
        );
    }
    out
}

/// `context show`'s request: nothing.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {}

/// The session context.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ShowData {
    /// Whether the config has `context.session`; without it there is no
    /// render.
    pub configured: bool,
    /// The render, exactly as AGENTS.md's session-context block holds it;
    /// empty when unconfigured.
    pub text: String,
    /// The size limit, in bytes.
    pub max_bytes: u64,
    /// Every configured pin, in order, as judged today.
    pub pins: Vec<Judged>,
}

/// `context.show`: the session context of the call's graph, read from its
/// committed objects in-process; it opens no store, writes nothing and
/// starts nothing.
pub(crate) fn show(call: &Call, _req: &ShowRequest) -> Report<ShowData> {
    let shown = in_process(|| match snapshot(call)? {
        Some(snapshot) => render_of(&snapshot, call.clock().now_ms),
        None => Ok(None),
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

/// `context pin`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinRequest {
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

/// A pin or an unpin.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ChangeData {
    /// The pin as the config now holds it (pin), or as it held it (unpin);
    /// null for an unpin no pin answers to.
    pub pin: Option<Pin>,
    /// The config change, as `config set` reports it; null when the
    /// committed config already was the change, and nothing was committed.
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

/// The pin a request asks for, checked before anything is read: one
/// lifetime, an `until` not past, a node of this graph named by id.
fn requested(req: &PinRequest, today: i64) -> Result<(), GraphError> {
    let id = req.id.trim();
    if id.is_empty() || id.contains([':', '/', '\\']) || id.chars().any(char::is_whitespace) {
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
            if node.id.starts_with(&handle) || node.legacy_id.as_deref() == Some(handle.as_str()) {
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
    };
    // The same pin again keeps its day; any other change is a new pin, in
    // the old one's place.
    let mut replaced = None;
    let pin = match session.pins.iter_mut().find(|p| p.id == pin.id) {
        Some(p) if p.by == pin.by && p.until == pin.until && p.permanent == pin.permanent => {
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
    if render.with(State::LeftOut).next().is_some() {
        return Err(refused(
            Code::ContextOverLimit,
            format!(
                "the pins in force would take the session context over its {} bytes",
                render.max_bytes
            ),
        )
        .with_hint("unpin something first, or raise context.session.max_bytes"));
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
    if ruling.is_none_or(|w| w.trim().is_empty()) {
        return Err(not_ruled("it needs their words (--ruling)"));
    }
    crate::mail::actor::outside_turns(call, actor)
        .map_err(|_| not_ruled("it's changed only outside every agent's turn"))
}

/// A commit message, with a person's words on one line when given.
fn with_ruling(mut message: String, ruling: Option<&str>) -> String {
    if let Some(words) = ruling.map(str::trim).filter(|w| !w.is_empty()) {
        let words: String = words
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        message.push_str(&format!("\n\nRuling: {words}"));
    }
    message
}

/// `context.pin`: pins a committed node of this graph with one lifetime,
/// through `config set`'s writer, and rewrites AGENTS.md's block. Every
/// check runs on the committed graph before anything is opened, so a
/// refusal writes nothing, the coordinator store included.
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
    // the committed graph first, and again under the config's lease.
    let work = |index: &Index, config: &Value| {
        let worked = pinned(index, config, req, today)?;
        if let Some(old) = &worked.replaced {
            ruled(
                call,
                &actor,
                &old.by,
                req.ruling.as_deref(),
                &snapshot.coordinators,
            )?;
        }
        Ok(worked)
    };
    let message = format!("context pin {} --by {}", req.id.trim(), req.by);
    changed(
        call,
        &snapshot,
        with_ruling(message, req.ruling.as_deref()),
        &work,
    )
}

/// `context.unpin`: removes a pin, through `config set`'s writer, and
/// rewrites AGENTS.md's block. A pin already gone is a warning, and the
/// block is still rewritten; a refusal writes nothing.
pub(crate) fn unpin(call: &Call, req: &UnpinRequest) -> Report<ChangeData> {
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
    // graph first, and again under the config's lease.
    let work = |_: &Index, config: &Value| {
        let worked = unpinned(config, req)?;
        if let Some(pin) = &worked.pin {
            ruled(
                call,
                &actor,
                &pin.by,
                req.ruling.as_deref(),
                &snapshot.coordinators,
            )?;
        }
        Ok(worked)
    };
    let message = format!("context unpin {}", req.id.trim());
    let mut report = changed(
        call,
        &snapshot,
        with_ruling(message, req.ruling.as_deref()),
        &work,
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
/// refusal (the AGENTS.md block's included) before anything is written;
/// then committed through `config set`'s writer, which works it out again
/// under the config's lease; then AGENTS.md's block, from the newest
/// committed config.
fn changed(
    call: &Call,
    snapshot: &Snapshot,
    message: String,
    work: &dyn Fn(&Index, &Value) -> Result<Worked, GraphError>,
) -> Report<ChangeData> {
    let target = match work(&snapshot.index, &snapshot.config)
        .and_then(|worked| Ok((worked, block_target(call, &snapshot.config)?)))
    {
        Ok(checked) => checked,
        Err(e) => return crate::op::failed(e),
    };
    let (worked, target) = target;
    let mut diagnostics = Vec::new();
    let mut pin = worked.pin;
    let mut config = None;
    if worked.changed {
        let cell = RefCell::new(None);
        let value = |at: &At<'_>, config: &Value| {
            let index = index_at(
                at.top,
                at.commit,
                at.graph_root,
                mdkg_graph::committed::DEFAULT_DIR,
            )?;
            let worked = work(&index, config)?;
            *cell.borrow_mut() = Some(worked.pin);
            Ok(worked.value)
        };
        let computed = Computed {
            message,
            value: &value,
        };
        let set = crate::config::set::run(call, KEY, &Change::Compute(&computed), false);
        diagnostics = set.diagnostics;
        let (Some(data), None) = (set.data, set.failure) else {
            return Report {
                data: None,
                diagnostics,
                failure: set.failure,
                busy: set.busy,
            };
        };
        pin = cell.into_inner().flatten();
        config = Some(data);
    }
    let projected =
        project(call, target).map_err(|e| match config.as_ref().and_then(|c| c.commit.as_ref()) {
            Some(commit) => e.with_hint(format!(
                "the config change is committed ({commit}); `{BIN} context show` reads it, and \
             pinning or unpinning again rewrites the block"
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
    top: PathBuf,
    /// Why it isn't written, when it isn't.
    skipped: Option<String>,
}

const AGENTS_MD: &str = "AGENTS.md";

/// A change's [`Target`], checked before anything is written: AGENTS.md
/// must be a regular file (or absent) whose block, if any, is whole.
/// `None` when the config's AGENTS.md projection is off. The shared graph
/// checkout is left alone: only graph files change there.
fn block_target(call: &Call, config: &Value) -> Result<Option<Target>, GraphError> {
    if !projections(config).agents_md() {
        return Ok(None);
    }
    let top = agents_top(call)?;
    let skipped = match mdkg_session::install::worktree::is_graph_checkout(&top) {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "this is the graph checkout; pin from your own checkout (with --root) to rewrite \
             its AGENTS.md, or read `{BIN} context show`"
        )),
        Err(e) => Some(format!(
            "can't tell whether this is the graph checkout, so its AGENTS.md is left alone: {}",
            e.message
        )),
    };
    if skipped.is_none() {
        let old = agents_text(&top)?;
        with_block(old.as_deref(), "").map_err(|()| bad_block(AGENTS_MD))?;
    }
    Ok(Some(Target { top, skipped }))
}

/// AGENTS.md's text at `top`: `None` when there's none; refused when it
/// isn't a regular file.
fn agents_text(top: &Path) -> Result<Option<String>, GraphError> {
    let path = top.join(AGENTS_MD);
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
        Some(Target { top, skipped: None }) => Some(block_lock(top)?),
        _ => None,
    };
    let snapshot = committed_graph(call)?;
    let Some(render) = render_of(&snapshot, call.clock().now_ms)? else {
        // No session at all (an unpin with nothing pinned): no block.
        let none = Render {
            text: String::new(),
            pins: Vec::new(),
            max_bytes: DEFAULT_MAX_BYTES,
        };
        return Ok((none, None));
    };
    let Some(target) = target else {
        return Ok((render, None));
    };
    if let Some(reason) = target.skipped {
        let skipped = AgentsMd {
            path: AGENTS_MD.into(),
            action: "skipped".into(),
            reason: Some(reason),
        };
        return Ok((render, Some(skipped)));
    }
    let old = agents_text(&target.top)?;
    let new = with_block(old.as_deref(), &render.text).map_err(|()| bad_block(AGENTS_MD))?;
    let action = match &old {
        Some(o) if *o == new => "unchanged",
        Some(_) => "updated",
        None => "created",
    };
    if action != "unchanged" {
        crate::record::edits::atomic_write(&target.top.join(AGENTS_MD), new.as_bytes()).map_err(
            |e| GraphError::failure(Code::IoWriteFailed, format!("can't write {AGENTS_MD}: {e}")),
        )?;
    }
    let written = AgentsMd {
        path: AGENTS_MD.into(),
        action: action.into(),
        reason: None,
    };
    Ok((render, Some(written)))
}

/// `context render`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenderRequest {
    /// Compare only: fail when AGENTS.md's block isn't the render, and
    /// write nothing.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub check: bool,
}

/// AGENTS.md's session-context block, rendered.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenderData {
    /// Whether the config has `context.session`; without it nothing is
    /// rendered and AGENTS.md is left alone.
    pub configured: bool,
    /// The render, exactly as the block now holds it (or, with `check`,
    /// would hold it); empty when unconfigured.
    pub text: String,
    /// Every configured pin, in order, as judged today: an expired one is
    /// `expired`, and isn't rendered.
    pub pins: Vec<Judged>,
    /// AGENTS.md's block (`updated` or `unchanged`); null when
    /// unconfigured.
    pub agents_md: Option<AgentsMd>,
}

/// The text before AGENTS.md's start marker and after its end marker:
/// `Ok(None)` with no block, `Err` for a broken or doubled one.
fn outside(text: &str) -> Result<Option<(&str, &str)>, ()> {
    Ok(block_span(text, BLOCK_START, BLOCK_END)?.map(|(s, _)| {
        let e = text
            .find(BLOCK_END)
            .map_or(text.len(), |e| e + BLOCK_END.len());
        (&text[..s], &text[e..])
    }))
}

/// AGENTS.md's text with the block between its markers holding `inner`,
/// for `context render`: refused when the file has no block (the render
/// writes only between markers it already has), a broken or doubled one,
/// or when the rewrite would change a byte outside the markers.
fn rendered_agents(old: Option<&str>, inner: &str) -> Result<String, GraphError> {
    let old = old.unwrap_or_default();
    let Some(before) = outside(old).map_err(|()| bad_block(AGENTS_MD))? else {
        return Err(GraphError::conflict(
            Code::ContextNoBlock,
            format!("{AGENTS_MD} has no mdkg:context block; nothing was written"),
        )
        .with_hint(format!(
            "put `{BLOCK_START}` and `{BLOCK_END}`, each on its own line, where the session \
             context goes, then render again"
        )));
    };
    let new = with_block(Some(old), inner).map_err(|()| bad_block(AGENTS_MD))?;
    if outside(&new).ok().flatten() != Some(before) {
        return Err(GraphError::conflict(
            Code::ContextBadBlock,
            format!(
                "rewriting {AGENTS_MD}'s mdkg:context block would change text outside its \
                 markers; nothing was written"
            ),
        )
        .with_hint("end the end marker's line with a line break, and keep other text off it"));
    }
    Ok(new)
}

/// The checkout `context render` writes in ([`agents_top`]): the AGENTS.md
/// in its graph's folder. Refused in the shared graph checkout, where only
/// graph files change.
fn render_top(call: &Call) -> Result<PathBuf, GraphError> {
    let top = agents_top(call)?;
    let refuse = |why: String| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!("{why}; nothing was written"),
        )
        .with_hint(format!(
            "render from your own checkout (with --root), or read `{BIN} context show`"
        ))
    };
    match mdkg_session::install::worktree::is_graph_checkout(&top) {
        Ok(false) => Ok(top),
        Ok(true) => Err(refuse(format!(
            "this is the graph checkout, so its {AGENTS_MD} is left alone"
        ))),
        Err(e) => Err(refuse(format!(
            "can't tell whether this is the graph checkout, so its {AGENTS_MD} is left alone: {}",
            e.message
        ))),
    }
}

/// What `context render` would write, every refusal decided.
struct Planned {
    /// The render; `None` when the config has no `context.session`.
    render: Option<Render>,
    /// The graph's own AGENTS.md: in its folder, as a path from the
    /// checkout's top.
    path: String,
    /// Its text, and the text the render gives it (the same when
    /// unconfigured).
    old: String,
    new: String,
}

/// [`Planned`], read from the committed graph and the graph's own
/// AGENTS.md in the checkout `top`; writes nothing. A pin whose id no
/// longer resolves is refused, and AGENTS.md's markers are checked even
/// with no `context.session`.
fn planned(call: &Call, top: &Path) -> Result<Planned, GraphError> {
    let snapshot = committed_graph(call)?;
    let render = render_of(&snapshot, call.clock().now_ms)?;
    let missing: Vec<&str> = render
        .iter()
        .flat_map(|r| &r.pins)
        .filter(|j| j.stale.as_deref() == Some("missing"))
        .map(|j| j.pin.id.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(GraphError::not_found(
            Code::ContextStalePin,
            format!(
                "pinned id(s) no longer resolve to a committed node of this graph: {}; nothing \
                 was written",
                missing.join(", ")
            ),
        )
        .with_hint(format!("`{BIN} context unpin <id>` removes each")));
    }
    let folder = top.join(&snapshot.graph_root);
    let old = agents_text(&folder)?;
    let new = rendered_agents(old.as_deref(), render.as_ref().map_or("", |r| &r.text))?;
    let old = old.unwrap_or_default();
    let path = Path::new(&snapshot.graph_root).join(AGENTS_MD);
    Ok(Planned {
        new: if render.is_some() { new } else { old.clone() },
        render,
        path: path.to_string_lossy().into_owned(),
        old,
    })
}

/// `context.render`: writes the graph's own AGENTS.md session-context
/// block (in the graph's folder), between the markers the file already
/// has, from the committed graph's pins, in process. An expired pin is
/// left out and reported; a pin whose id no longer resolves, a missing or
/// broken block, or a rewrite that would change text outside the markers
/// is refused, and nothing is written. With `check` it only compares, and
/// fails when the block differs. The lock is taken only to write.
pub(crate) fn render_op(call: &Call, req: &RenderRequest) -> Report<RenderData> {
    let rendered = in_process(|| -> Result<_, GraphError> {
        let top = render_top(call)?;
        let plan = planned(call, &top)?;
        if plan.render.is_none() || plan.old == plan.new {
            return Ok((plan, "unchanged"));
        }
        if req.check {
            return Err(GraphError::new(
                mdkg_graph::ErrorKind::Validation,
                Diagnostic::error(
                    Code::ContextBlockDiffers,
                    format!("{}'s mdkg:context block isn't the render", plan.path),
                ),
            )
            .with_hint(format!("`{BIN} context render` rewrites it")));
        }
        // Read again under the lock a pin holds from reading the
        // committed config to the write, so the block ends at the later
        // change's config.
        let _lock = block_lock(&top)?;
        let plan = planned(call, &top)?;
        if plan.render.is_none() || plan.old == plan.new {
            return Ok((plan, "unchanged"));
        }
        crate::record::edits::atomic_write(&top.join(&plan.path), plan.new.as_bytes()).map_err(
            |e| {
                GraphError::failure(
                    Code::IoWriteFailed,
                    format!("can't write {}: {e}", plan.path),
                )
            },
        )?;
        Ok((plan, "updated"))
    });
    let (plan, action) = match rendered {
        Ok(rendered) => rendered,
        Err(e) => return crate::op::failed(e),
    };
    let Some(render) = plan.render else {
        return Report::ok(RenderData {
            configured: false,
            text: String::new(),
            pins: Vec::new(),
            agents_md: None,
        });
    };
    let mut diagnostics: Vec<Diagnostic> = render
        .with(State::Expired)
        .map(|j| {
            Diagnostic::warning(
                Code::ContextExpiredPin,
                format!(
                    "the pin of {} expired after {}, so it isn't rendered",
                    j.pin.id,
                    j.pin.until.as_deref().unwrap_or_default()
                ),
            )
            .with_hint(format!("`{BIN} context unpin {}` removes it", j.pin.id))
        })
        .collect();
    diagnostics.extend(warnings(&render));
    let mut report = Report::ok(RenderData {
        configured: true,
        text: render.text,
        pins: render.pins,
        agents_md: Some(AgentsMd {
            path: plan.path,
            action: action.into(),
            reason: None,
        }),
    });
    report.diagnostics = diagnostics;
    report
}

/// `doctor`'s `context` check, on the committed graph of the checkout
/// `folder` is in, in either mode: fails on a pin whose node is stale
/// (expired or not); warns about an expired pin, lines left out, and an
/// AGENTS.md block that isn't the render (edited by hand, or a pin expired
/// since it was written). Skipped with no `context.session`.
pub(crate) fn doctor_check(folder: &Path, projections: &Projections, now_ms: u64) -> Check {
    let render = match snapshot_at(folder).and_then(|s| match s {
        Some(snapshot) => render_of(&snapshot, now_ms),
        None => Ok(None),
    }) {
        Ok(Some(render)) => render,
        Ok(None) => {
            return check(
                KEY,
                Status::Skip,
                "no context.session in the committed config",
            );
        }
        // A config that can't be read fails the config check.
        Err(e) if e.code() == Code::ConfigInvalid => {
            return check(
                KEY,
                Status::Skip,
                "the config check reports context.session",
            );
        }
        Err(e) => {
            return check(
                KEY,
                Status::Warning,
                format!("can't read the committed graph: {}", e.diagnostic.message),
            );
        }
    };
    let ids = |keep: &dyn Fn(&Judged) -> bool| {
        render
            .pins
            .iter()
            .filter(|j| keep(j))
            .map(|j| j.pin.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let stale = ids(&|j| j.stale.is_some());
    if !stale.is_empty() {
        return check(KEY, Status::Error, format!("stale pins: {stale}"))
            .hint(format!("`{BIN} context unpin <id>` removes each"));
    }
    let mut warn = Vec::new();
    let expired = ids(&|j| j.state == State::Expired);
    if !expired.is_empty() {
        warn.push(format!("expired pins: {expired}"));
    }
    let left = ids(&|j| j.state == State::LeftOut);
    if !left.is_empty() {
        warn.push(format!(
            "left out to stay within {} bytes: {left}",
            render.max_bytes
        ));
    }
    if projections.agents_md() {
        let top =
            mdkg_git::checked_worktree(folder).map_or_else(|_| folder.to_path_buf(), |c| c.top);
        let text = std::fs::read_to_string(top.join(AGENTS_MD)).unwrap_or_default();
        match block_in(&text) {
            Err(()) => warn.push("AGENTS.md's context block is broken or doubled".into()),
            Ok(None) => warn.push("AGENTS.md has no context block".into()),
            Ok(Some(block)) if block != render.text => warn.push(
                "AGENTS.md's context block isn't the render (edited by hand, or a pin expired \
                 since it was written)"
                    .into(),
            ),
            Ok(Some(_)) => {}
        }
    }
    let in_force = render.with(State::InForce).count();
    if warn.is_empty() {
        return check(KEY, Status::Ok, format!("{in_force} pin(s) in force"));
    }
    check(KEY, Status::Warning, warn.join("; ")).hint(format!(
        "`{BIN} context unpin <id>` drops an expired pin and rewrites the block; pinning a pin \
         again rewrites it too"
    ))
}

#[cfg(test)]
mod tests;
