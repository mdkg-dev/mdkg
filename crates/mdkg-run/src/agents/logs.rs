//! `agents logs` (API v1 A11, A18): a turn's output journal, normalized
//! across harnesses, and an agent's turns one after another. NDJSON with
//! `--json`, one bare `mdkg.api.turn_output.v1` per line, flushed per
//! line; a refusal before the stream starts is a `mdkg.agents.logs.v1`
//! envelope instead.
//!
//! - `--turn <turn_id>`: that turn's journal; with `--follow` it closes
//!   after the turn's `turn.ended`.
//! - `--follow` alone: the agent's turns in number order, each from its
//!   `turn.started` to its `turn.ended`, never closing at a turn's end, with
//!   `agent.state` frames when it starts and whenever the state changes.
//! - neither: the current turn, else the last one, and exit.
//!
//! Positions (`--after`): `<turn_id>:<seq>` resumes after that event,
//! `<turn_id>:end` starts with the turn after that one, `turn:<N>` with
//! turn number N; with `--turn`, a plain `<seq>` too.
//!
//! It is a stream operation ([`open`]): a subscription whose source reads
//! the index, the supervisors' registry and the journal's tail, and ends
//! with the stream ([`Source::finished`]). It waits on the supervisors'
//! lifecycle doorbell, which a turn's start and end ring; a journal
//! append rings nothing yet, so while it streams it also looks again
//! every [`poll_interval`] ([`Source::look_within`]), the one timed look
//! until the journal's writer rings.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::supervise::registry;
use crate::turn::index::{self, Entry, Index};
use crate::turn::observe;
use mdkg_format::time::rfc3339_ms;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::{GraphRef as _, Report};
use mdkg_session::journal::{self, Event};
use mdkg_session::state;
use serde::Serialize;
use serde_json::{Value, json};

use super::config;
use mdkg_api::agents::{configured, known, run_error, unknown_agent};
use mdkg_api::sub::{Source, Subscribed, Subscription};
use mdkg_api::{Call, op};

/// What to stream: the command's arguments, less how it prints.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogsRequest {
    /// The agent's name.
    pub agent: String,
    /// Only this turn (its turn id).
    #[serde(default)]
    pub turn: Option<String>,
    /// Keep following: a turn until it ends, or the agent's turns for good.
    #[serde(default)]
    pub follow: bool,
    /// Start after this position: `<turn_id>:<seq>`, `<turn_id>:end` or
    /// `turn:<N>` (with a turn, a plain seq too).
    #[serde(default)]
    pub after: Option<String>,
    /// Also send native events no mapping covers.
    #[serde(default)]
    pub native: bool,
}

/// What a refusal carries.
#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
pub struct LogsData {
    /// The turn's retained receipt, its lasting record, when its output is
    /// gone (`api.output_gone`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<PathBuf>,
    /// The earliest position still held, when the one given is past the
    /// index's trim (`api.cursor_expired`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub earliest: Option<String>,
}

/// How often a follow looks: `$MDKG_WAIT_POLL_MS`, else once a second.
pub fn poll_interval() -> Duration {
    let ms = std::env::var("MDKG_WAIT_POLL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000u64);
    Duration::from_millis(ms.max(10))
}

/// A refusal before the stream starts, with what it carries.
#[derive(Debug)]
pub struct Refusal(pub GraphError, pub LogsData);

impl From<GraphError> for Refusal {
    fn from(e: GraphError) -> Self {
        Self(e, LogsData::default())
    }
}

/// Where a stream starts.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Position {
    /// After `seq` of this turn, then every later turn.
    After(String, u64),
    /// With the turn after this one.
    End(String),
    /// With turn number N.
    Number(u64),
}

fn bad_cursor(text: &str) -> GraphError {
    GraphError::usage(
        Code::ApiBadCursor,
        format!("{text:?} isn't a position: use <turn_id>:<seq>, <turn_id>:end or turn:<N>"),
    )
    .with_hint("pass the follow_from that agents status returns, as it is")
}

fn parse_position(text: &str) -> Result<Position, GraphError> {
    if let Some(n) = text.strip_prefix("turn:") {
        return n
            .parse::<u64>()
            .ok()
            .filter(|n| *n >= 1)
            .map(Position::Number)
            .ok_or_else(|| bad_cursor(text));
    }
    let (id, rest) = text.rsplit_once(':').ok_or_else(|| bad_cursor(text))?;
    if uuid::Uuid::parse_str(id).is_err() {
        return Err(bad_cursor(text));
    }
    match rest {
        "end" => Ok(Position::End(id.into())),
        seq => seq
            .parse::<u64>()
            .map(|s| Position::After(id.into(), s))
            .map_err(|_| bad_cursor(text)),
    }
}

/// Where `--after` resumes after a line. Opaque to readers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    /// A journal event: `<turn_id>:<seq>`.
    Seq,
    /// A synthesized `turn.ended` (no journal end, or its output purged):
    /// `<turn_id>:end`, so a resume starts with the next turn and never sees
    /// it again.
    End,
    /// No resume point: `agent.state`, and the synthesized `turn.started`
    /// of a purged turn, which a resume from the line before replays.
    None,
}

/// Where a resume after `event` starts, when the line is a resume point.
fn position(event: &Event, resume: Resume) -> Option<String> {
    let turn_id = event.turn.as_deref().and_then(|t| t.rsplit('/').next());
    match (resume, turn_id, event.seq) {
        (Resume::Seq, Some(id), Some(seq)) => Some(format!("{id}:{seq}")),
        (Resume::End, Some(id), _) => Some(format!("{id}:end")),
        _ => None,
    }
}

/// The event as a line, with its resume position.
pub fn with_position(event: &Event, resume: Resume) -> Value {
    let mut line = serde_json::to_value(event).unwrap_or_default();
    if let (Some(position), Some(obj)) = (position(event, resume), line.as_object_mut()) {
        obj.insert("position".into(), Value::String(position));
    }
    line
}

/// One line of the stream: a turn output event, and where a resume after
/// it starts. Its JSON is the event with its own resume position
/// ([`with_position`]), as `--json` prints it.
#[derive(Debug, Clone)]
pub struct Line {
    event: Event,
    resume: Resume,
    /// The last resume point at or before this line: a stream opened
    /// again from it gives the lines after this one.
    cursor: String,
}

impl Line {
    /// The turn output event.
    pub fn event(&self) -> &Event {
        &self.event
    }

    /// Where a resume after this line starts.
    pub fn cursor(&self) -> &str {
        &self.cursor
    }
}

impl Serialize for Line {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        with_position(&self.event, self.resume).serialize(s)
    }
}

fn synthetic(agent: &str, turn_id: &str, seq: u64, kind: &str, data: Value) -> Event {
    Event {
        schema: journal::SCHEMA.into(),
        turn: Some(journal::turn_uri(agent, turn_id)),
        seq: Some(seq),
        time: rfc3339_ms(mdkg_format::time::now_ms()),
        kind: kind.into(),
        data,
    }
}

fn agent_state_frame(state: &str) -> Event {
    Event {
        schema: journal::SCHEMA.into(),
        turn: None,
        seq: None,
        time: rfc3339_ms(mdkg_format::time::now_ms()),
        kind: "agent.state".into(),
        data: json!({"state": state}),
    }
}

/// The turn's derived end, when its evidence says it's over.
fn derived_end(dir: &Path, agent: &str, entry: &Entry, events: Option<&[Event]>) -> Option<Value> {
    let derived = index::derive(dir, agent, entry, events, index::launcher_alive);
    (derived.state != "running").then(|| json!({"outcome": derived.outcome}))
}

fn output_gone(dir: &Path, agent: &str, turn_id: &str) -> Refusal {
    let receipt = index::receipt_path(dir, agent, turn_id);
    Refusal(
        GraphError::new(
            ErrorKind::NotFound,
            Diagnostic::error(
                Code::ApiOutputGone,
                format!("turn {turn_id}'s output was purged"),
            ),
        )
        .with_hint("its receipt is the lasting record"),
        LogsData {
            receipt: receipt.exists().then_some(receipt),
            earliest: None,
        },
    )
}

fn expired(index: &Index) -> Refusal {
    Refusal(
        GraphError::new(
            ErrorKind::Conflict,
            Diagnostic::error(
                Code::ApiCursorExpired,
                "the position names a turn the index no longer holds",
            ),
        )
        .with_hint("start again from the earliest position, or from agents status"),
        LogsData {
            receipt: None,
            earliest: index.earliest().map(|e| format!("turn:{}", e.start.number)),
        },
    )
}

/// What one look gives: the lines to send, or a refusal.
type Look = Result<Vec<Line>, Refusal>;

/// The lines of the stream as they're made: each with the last resume
/// point, and native events left out unless asked for.
#[derive(Debug)]
struct Out {
    native: bool,
    cursor: String,
    lines: Vec<Line>,
}

impl Out {
    fn send(&mut self, event: &Event) {
        self.send_at(event, Resume::Seq);
    }

    fn send_at(&mut self, event: &Event, resume: Resume) {
        if event.kind == "native" && !self.native {
            return;
        }
        if let Some(position) = position(event, resume) {
            self.cursor = position;
        }
        self.lines.push(Line {
            event: event.clone(),
            resume,
            cursor: self.cursor.clone(),
        });
    }

    fn take(&mut self) -> Vec<Line> {
        std::mem::take(&mut self.lines)
    }

    /// Whether a look has lines to give.
    fn any(&self) -> bool {
        !self.lines.is_empty()
    }
}

/// `agents logs` on the call's graph: a subscription to `req`'s lines
/// (A11, A18). A refusal comes before any line, with what it carries.
pub(crate) fn open(call: &Call, req: &LogsRequest) -> Subscribed<Line, LogsData> {
    let (logs, after) = first_look(call.root(), req).map_err(refused)?;
    // A turn's start and end are lifecycle events on the coordinator's
    // log, whose appends ring the store's watchers; a journal append rings
    // nothing yet ([`Source::look_within`]).
    let bell = crate::supervise::events::doorbell(&logs.dir)
        .map_err(|e| op::failed(e.into_graph_error()))?;
    Ok(Subscription::on(call, &bell, Some(after), logs))
}

/// `req`'s stream in the graph at `root`, with its first look's lines
/// ready, and where it starts. The first look is here, at the open: a
/// refusal that comes before any line carries its data, which a refusal
/// after the open can't. The cursor is where the stream starts, not past
/// the first look's lines, until a line is given: a reader that saves it
/// then and opens again from it reads those lines again.
fn first_look(root: &Path, req: &LogsRequest) -> Result<(Logs, String), Refusal> {
    let mut logs = Logs::start(root, root, req)?;
    let after = logs.out.cursor.clone();
    logs.ready = logs.look()?;
    Ok((logs, after))
}

/// A refusal as a stream's report.
fn refused(Refusal(e, data): Refusal) -> Report<LogsData> {
    Report {
        data: Some(data),
        ..op::failed(e)
    }
}

/// The stream's source: one turn, or an agent's turns one after another.
#[derive(Debug)]
struct Logs {
    dir: PathBuf,
    agent: String,
    follow: bool,
    out: Out,
    /// The first look's lines, which [`open`] took.
    ready: Vec<Line>,
    stream: Stream,
    done: bool,
}

#[derive(Debug)]
enum Stream {
    Turn(Box<OneTurn>),
    Agent(Box<AgentTurns>),
    /// The agent has no turn to show.
    Empty,
}

impl Logs {
    /// Where `a`'s stream starts, in the graph at `root` whose checkout's
    /// top is `top`, or the refusal.
    fn start(root: &Path, top: &Path, a: &LogsRequest) -> Result<Self, Refusal> {
        state::check_name(&a.agent).map_err(run_error)?;
        let dir = state::run_dir(top).map_err(run_error)?;
        let turns = index::read(&dir, &a.agent).map_err(run_error)?;
        let (found, _) = registry::list(&dir).unwrap_or_default();
        let defined = || -> Result<bool, GraphError> {
            let snapshot = config(root)?;
            Ok(configured(&snapshot.effective.values).contains(&a.agent)
                || known(&dir).contains(&a.agent))
        };
        if turns.entries.is_empty()
            && !found.iter().any(|f| f.record.agents.contains_key(&a.agent))
            && !defined()?
        {
            return Err(unknown_agent(&a.agent).into());
        }
        let turn = match &a.turn {
            Some(turn_id) => Some(turn_id.clone()),
            // The current turn, else the last one.
            None if !a.follow => {
                let view = observe::agent(&dir, &a.agent, &found, false);
                view.current_turn
                    .map(|t| t.turn_id)
                    .or(view.last_turn.map(|t| t.turn_id))
            }
            None => None,
        };
        let (stream, cursor) = match turn {
            Some(turn_id) => {
                let one = OneTurn::start(&dir, &a.agent, &turn_id, a)?;
                let cursor = match one.after {
                    u64::MAX => format!("{turn_id}:end"),
                    after => format!("{turn_id}:{after}"),
                };
                (Stream::Turn(Box::new(one)), cursor)
            }
            None if a.follow => {
                let turns = AgentTurns::start(&dir, &a.agent, turns, a)?;
                let cursor = a
                    .after
                    .clone()
                    .unwrap_or_else(|| format!("turn:{}", turns.number));
                (Stream::Agent(Box::new(turns)), cursor)
            }
            None => (Stream::Empty, String::new()),
        };
        Ok(Self {
            done: matches!(stream, Stream::Empty),
            dir,
            agent: a.agent.clone(),
            follow: a.follow,
            out: Out {
                native: a.native,
                cursor,
                lines: Vec::new(),
            },
            ready: Vec::new(),
            stream,
        })
    }

    /// The lines there are now; none when it waits for more.
    fn look(&mut self) -> Look {
        if self.done {
            return Ok(Vec::new());
        }
        let ctx = Ctx {
            dir: &self.dir,
            agent: &self.agent,
            follow: self.follow,
        };
        let done = match &mut self.stream {
            Stream::Turn(one) => one.look(&ctx, &mut self.out)?,
            Stream::Agent(turns) => {
                turns.look(&ctx, &mut self.out);
                false
            }
            Stream::Empty => true,
        };
        self.done = done;
        Ok(self.out.take())
    }
}

impl Source for Logs {
    type Event = Line;

    fn read(&mut self, _after: Option<&str>) -> Result<Vec<Line>, Report<()>> {
        // The source keeps its own place: a subscription reads again only
        // once every line it gave is passed.
        if !self.ready.is_empty() {
            return Ok(std::mem::take(&mut self.ready));
        }
        self.look().map_err(|Refusal(e, _)| op::failed(e))
    }

    fn cursor(&self, line: &Line) -> String {
        line.cursor.clone()
    }

    fn finished(&self) -> bool {
        self.done && self.ready.is_empty()
    }

    fn look_within(&self) -> Option<Duration> {
        (!self.done).then(poll_interval)
    }

    /// No writer rings for a line: a journal append rings nothing, so a
    /// line found at the doorbell's safety look is no missed ring.
    fn rung(&self, _line: &Line) -> bool {
        false
    }
}

/// What every look reads from.
struct Ctx<'a> {
    dir: &'a Path,
    agent: &'a str,
    follow: bool,
}

/// One turn's journal, to its end when followed.
#[derive(Debug)]
struct OneTurn {
    turn_id: String,
    /// The seq to send after (`u64::MAX`: the turn's end, so nothing).
    after: u64,
    /// The index's entry when the stream started.
    entry: Option<Entry>,
    tail: journal::Tail,
    /// Whether the journal's first events were read.
    started: bool,
    seen: Vec<Event>,
    last: u64,
}

impl OneTurn {
    fn start(dir: &Path, agent: &str, turn_id: &str, a: &LogsRequest) -> Result<Self, Refusal> {
        // A turn id is a UUID, never a path.
        if uuid::Uuid::parse_str(turn_id).is_err() {
            return Err(GraphError::usage(
                Code::UsageBadValue,
                format!("{turn_id:?} isn't a turn id"),
            )
            .into());
        }
        let after = match a.after.as_deref() {
            None => 0,
            Some(text) if text.bytes().all(|b| b.is_ascii_digit()) && !text.is_empty() => {
                text.parse().map_err(|_| bad_cursor(text))?
            }
            Some(text) => match parse_position(text)? {
                Position::After(id, seq) if id == turn_id => seq,
                Position::End(id) if id == turn_id => u64::MAX,
                _ => return Err(bad_cursor(text).into()),
            },
        };
        let index = index::read(dir, agent).map_err(run_error)?;
        Ok(Self {
            turn_id: turn_id.to_owned(),
            after,
            entry: index.find(turn_id).cloned(),
            tail: journal::Tail::new(dir, agent, turn_id),
            started: false,
            seen: Vec::new(),
            last: 0,
        })
    }

    /// The index's entry for the turn now, else the one it started with.
    fn entry(&self, ctx: &Ctx<'_>) -> Option<Entry> {
        index::read(ctx.dir, ctx.agent)
            .ok()
            .and_then(|i| i.find(&self.turn_id).cloned())
            .or_else(|| self.entry.clone())
    }

    /// Sends what's new; true once the stream is over.
    fn look(&mut self, ctx: &Ctx<'_>, out: &mut Out) -> Result<bool, Refusal> {
        let (dir, agent, turn_id) = (ctx.dir, ctx.agent, self.turn_id.as_str());
        if !self.started {
            match self.tail.read_new() {
                Ok(Some(first)) => {
                    self.started = true;
                    return Ok(self.send(first, ctx, out));
                }
                Ok(None) => (),
                // A journal that's there but can't be read isn't one not
                // written yet. Followed, it's read again, as every other
                // read of a follower is; once, it refuses rather than wait
                // on it in silence.
                Err(e) if !ctx.follow => {
                    return Err(run_error(mdkg_session::RunError::io(
                        &format!("can't read turn {turn_id}'s output journal"),
                        e,
                    ))
                    .into());
                }
                Err(_) => return Ok(false),
            }
            let unknown = |why: String| -> Refusal {
                GraphError::new(
                    ErrorKind::NotFound,
                    Diagnostic::error(Code::ApiUnknownResource, why),
                )
                .into()
            };
            let Some(entry) = self.entry(ctx) else {
                if index::receipt_path(dir, agent, turn_id).exists() {
                    return Err(output_gone(dir, agent, turn_id));
                }
                return Err(unknown(format!("{agent} has no turn {turn_id}")));
            };
            // No journal yet is a turn just starting (its index line comes
            // first), or an attempt that never got one: neither was purged.
            let derived = index::derive(dir, agent, &entry, None, index::launcher_alive);
            if derived.state == "running" {
                return Ok(!ctx.follow);
            }
            if derived.outcome.as_deref() == Some("not_started") {
                return Err(unknown(format!("{agent}'s turn {turn_id} never started")));
            }
            return Err(output_gone(dir, agent, turn_id));
        }
        if let Some(entry) = self.entry(ctx)
            && let Some(data) = derived_end(dir, agent, &entry, Some(&self.seen))
        {
            // Over by its evidence, without a journal end: say so, once.
            // A journal that can't be read just now isn't one with nothing
            // left: try again rather than end past what it still holds.
            let Ok(tail_end) = self.tail.read_new() else {
                return Ok(false);
            };
            let tail_end = tail_end.unwrap_or_default();
            if tail_end.is_empty() {
                // Not again for a resume past this turn (`<turn_id>:end`).
                if self.after != u64::MAX {
                    out.send_at(
                        &synthetic(agent, turn_id, self.last + 1, "turn.ended", data),
                        Resume::End,
                    );
                }
                return Ok(true);
            }
            return Ok(self.send(tail_end, ctx, out));
        }
        let batch = self.tail.read_new().ok().flatten().unwrap_or_default();
        Ok(self.send(batch, ctx, out))
    }

    /// Sends `batch` past the resume point; true once the stream is over:
    /// unfollowed, or at the turn's end.
    fn send(&mut self, batch: Vec<Event>, ctx: &Ctx<'_>, out: &mut Out) -> bool {
        let mut ended = false;
        for e in batch {
            self.last = self.last.max(e.seq.unwrap_or(0));
            ended |= e.kind == "turn.ended";
            if e.seq.unwrap_or(0) > self.after {
                out.send(&e);
            }
            self.seen.push(e);
        }
        !ctx.follow || ended
    }
}

/// An agent's turns in number order, for good.
#[derive(Debug)]
struct AgentTurns {
    /// The turn to send, and the seq to resume after in it.
    number: u64,
    after: u64,
    /// The agent state last sent.
    state: Option<String>,
    tail: Option<(Entry, journal::Tail, Vec<Event>)>,
}

impl AgentTurns {
    fn start(dir: &Path, agent: &str, turns: Index, a: &LogsRequest) -> Result<Self, Refusal> {
        let (number, after) = match a.after.as_deref().map(parse_position).transpose()? {
            Some(Position::After(id, seq)) => match turns.find(&id) {
                Some(e) => (e.start.number, seq),
                None => return Err(expired(&turns)),
            },
            Some(Position::End(id)) => match turns.find(&id) {
                Some(e) => (e.start.number + 1, 0),
                None => return Err(expired(&turns)),
            },
            Some(Position::Number(n)) => {
                if turns.earliest().is_some_and(|e| n < e.start.number) {
                    return Err(expired(&turns));
                }
                (n, 0)
            }
            None => {
                let (found, _) = registry::list(dir).unwrap_or_default();
                let view = observe::agent(dir, agent, &found, false);
                match view.current_turn {
                    Some(t) => (t.number, 0),
                    None => (turns.next_number(), 0),
                }
            }
        };
        Ok(Self {
            number,
            after,
            state: None,
            tail: None,
        })
    }

    /// Sends what's new, one journal read or one gone turn at a time: a
    /// look that sent lines returns them, and the subscription reads again
    /// at once while lines come. So a long backlog is never held whole,
    /// and a stop is seen between its batches.
    fn look(&mut self, ctx: &Ctx<'_>, out: &mut Out) {
        let (dir, agent) = (ctx.dir, ctx.agent);
        loop {
            let index = index::read(dir, agent).unwrap_or_default();
            let (found, _) = registry::list(dir).unwrap_or_default();
            let now = observe::agent(dir, agent, &found, false).state;
            if self.state.as_deref() != Some(now.as_str()) {
                out.send(&agent_state_frame(&now));
                self.state = Some(now);
            }
            if self.tail.is_none() {
                match index.by_number(self.number) {
                    Some(entry) => {
                        let mut t = journal::Tail::new(dir, agent, &entry.start.turn_id);
                        match t.read_new() {
                            Ok(Some(first)) => self.tail = Some((entry.clone(), t, first)),
                            // Unreadable just now is not purged: an end
                            // here would skip a journal still retained.
                            Err(_) => return,
                            Ok(None) => {
                                // Its output is gone: the turn still shows,
                                // never skipped silently.
                                let id = &entry.start.turn_id;
                                let derived =
                                    index::derive(dir, agent, entry, None, index::launcher_alive);
                                if derived.state == "running" {
                                    return;
                                }
                                out.send_at(
                                    &synthetic(
                                        agent,
                                        id,
                                        1,
                                        "turn.started",
                                        json!({"turn_id": id, "number": entry.start.number}),
                                    ),
                                    Resume::None,
                                );
                                out.send_at(
                                    &synthetic(
                                        agent,
                                        id,
                                        2,
                                        "turn.ended",
                                        json!({"outcome": derived.outcome, "output_gone": true}),
                                    ),
                                    Resume::End,
                                );
                                self.next_turn();
                                return;
                            }
                        }
                    }
                    None if index.entries.iter().any(|e| e.start.number > self.number) => {
                        // A number no attempt holds: go on to the next.
                        self.next_turn();
                        continue;
                    }
                    None => return,
                }
            }
            let (entry, t, pending) = self.tail.as_mut().expect("a turn is open");
            let mut ended = false;
            let mut last = 0;
            for e in std::mem::take(pending) {
                last = last.max(e.seq.unwrap_or(0));
                ended |= e.kind == "turn.ended";
                if e.seq.unwrap_or(0) > self.after {
                    out.send(&e);
                }
            }
            self.after = self.after.max(last);
            if !ended {
                // A read that fails is retried, never taken for an empty
                // journal.
                let Ok(more) = t.read_new() else {
                    return;
                };
                let more = more.unwrap_or_default();
                if !more.is_empty() {
                    *pending = more;
                    if out.any() {
                        return;
                    }
                    continue;
                }
                let entry = index
                    .find(&entry.start.turn_id)
                    .cloned()
                    .unwrap_or(entry.clone());
                let Ok(events) = journal::read(dir, agent, &entry.start.turn_id) else {
                    return;
                };
                let Some(data) = derived_end(dir, agent, &entry, events.as_deref()) else {
                    return;
                };
                let Ok(more) = t.read_new() else {
                    return;
                };
                let more = more.unwrap_or_default();
                if !more.is_empty() {
                    *pending = more;
                    if out.any() {
                        return;
                    }
                    continue;
                }
                out.send_at(
                    &synthetic(
                        agent,
                        &entry.start.turn_id,
                        self.after + 1,
                        "turn.ended",
                        data,
                    ),
                    Resume::End,
                );
            }
            self.next_turn();
            if out.any() {
                return;
            }
        }
    }

    fn next_turn(&mut self) {
        self.tail = None;
        self.number += 1;
        self.after = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::index::{End, Start};

    /// A git repository holding `agent`'s `turns` ended turns, each with
    /// `lines` text events: the run folder's index and journals, written
    /// by the run crate's own writers.
    fn turns(agent: &str, turns: u64, lines: u64) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mdkg-logs-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("dir");
        crate::test_git::init(&dir, "main");
        let run = state::run_dir(&dir).expect("run dir");
        for number in 1..=turns {
            let turn_id = uuid::Uuid::now_v7().to_string();
            let start = Start {
                turn_id: turn_id.clone(),
                number,
                files: format!("turn-{number}"),
                started_at: "2026-11-14T00:00:00Z".into(),
                supervisor_id: None,
                host: "here".into(),
                pid: std::process::id(),
                pid_started_at: None,
                pid_start_token: None,
                cause: None,
                session_start: None,
            };
            index::append(&run, agent, &index::Line::Start(start)).expect("start");
            let mut w = journal::Writer::create(&run, agent, &turn_id, number).expect("journal");
            for k in 0..lines {
                w.write("text", json!({"text": format!("line {k}")}), false)
                    .expect("text");
            }
            w.ended("replied").expect("end");
            let end = End {
                turn_id,
                ended_at: "2026-11-14T00:00:01Z".into(),
                outcome: "replied".into(),
            };
            index::append(&run, agent, &index::Line::End(end)).expect("end line");
        }
        dir
    }

    fn turn_numbers(page: &[Line]) -> Vec<u64> {
        let mut n: Vec<u64> = page
            .iter()
            .filter(|l| l.event().kind == "turn.started")
            .filter_map(|l| l.event().data["number"].as_u64())
            .collect();
        n.dedup();
        n
    }

    /// Following from an old position gives the backlog a turn per read,
    /// never all of it in one; and the cursor the open reports is where
    /// the stream starts, not past the first look's lines (review 1 of
    /// the stream form, F1 and F2).
    #[test]
    fn a_follow_from_an_old_position_reads_its_backlog_a_turn_at_a_time() {
        let dir = turns("rev", 3, 4);
        let req = LogsRequest {
            agent: "rev".into(),
            follow: true,
            after: Some("turn:1".into()),
            ..LogsRequest::default()
        };
        let (mut logs, after) = first_look(&dir, &req).expect("open");
        assert_eq!(after, "turn:1");
        // The first look read past it: the open's cursor isn't there.
        let last = logs.ready.last().expect("the first turn's lines");
        assert_ne!(last.cursor(), after);
        let mut pages = Vec::new();
        loop {
            let page = logs.read(None).expect("read");
            if page.is_empty() {
                break;
            }
            pages.push(page);
        }
        let numbers: Vec<Vec<u64>> = pages.iter().map(|p| turn_numbers(p)).collect();
        assert_eq!(numbers, [[1], [2], [3]], "{pages:#?}");
        for page in &pages {
            let kinds: Vec<&str> = page.iter().map(|l| l.event().kind.as_str()).collect();
            assert_eq!(kinds.last(), Some(&"turn.ended"), "{kinds:?}");
            assert_eq!(kinds.iter().filter(|k| **k == "text").count(), 4);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agents_logs_never_exposes_secrets_from_claude_or_opencode_tool_args() {
        let secrets = [
            concat!("Bearer s", "k-live-auth-secret-999"),
            "X-Amz-Signature=abcdef0123456789deadbeef",
            "api_key=sk_live_signed_url_secret",
        ];
        let cases: &[(mdkg_session::Harness, &[&str])] = &[
            (
                mdkg_session::Harness::Claude,
                &[
                    concat!(
                        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"curl -H 'Authorization: Bearer s"#,
                        r#"k-live-auth-secret-999' https://api.example.invalid"}}]}}"#
                    ),
                    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"WebFetch","input":{"url":"https://bucket.example.invalid/item?api_key=sk_live_signed_url_secret&X-Amz-Signature=abcdef0123456789deadbeef"}}]}}"#,
                ],
            ),
            (
                mdkg_session::Harness::OpenCode,
                &[
                    concat!(
                        r#"{"type":"tool_use","sessionID":"ses","part":{"type":"tool","callID":"c1","tool":"bash","state":{"status":"completed","input":{"command":"curl -H 'Authorization: Bearer s"#,
                        r#"k-live-auth-secret-999' https://api.example.invalid"}}}}"#
                    ),
                    r#"{"type":"tool","sessionID":"ses","part":{"type":"tool","callID":"c2","tool":"webfetch","state":{"status":"completed","input":{"url":"https://bucket.example.invalid/item?api_key=sk_live_signed_url_secret&X-Amz-Signature=abcdef0123456789deadbeef"}}}}"#,
                ],
            ),
        ];

        for (harness, native_lines) in cases {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-logs-secret-{}-{}",
                harness.as_str(),
                uuid::Uuid::now_v7()
            ));
            std::fs::create_dir_all(&dir).expect("dir");
            crate::test_git::init(&dir, "main");
            let run = state::run_dir(&dir).expect("run dir");
            let turn_id = uuid::Uuid::now_v7().to_string();
            index::append(
                &run,
                "rev",
                &index::Line::Start(Start {
                    turn_id: turn_id.clone(),
                    number: 1,
                    files: "turn-1".into(),
                    started_at: "2026-11-14T00:00:00Z".into(),
                    supervisor_id: None,
                    host: "here".into(),
                    pid: std::process::id(),
                    pid_started_at: None,
                    pid_start_token: None,
                    cause: None,
                    session_start: None,
                }),
            )
            .expect("start");
            let writer = journal::Writer::create(&run, "rev", &turn_id, 1).expect("journal");
            let mut sink = crate::turn::live::Sink {
                writer,
                parser: crate::turn::live::Parser::new(*harness),
                failed: None,
            };
            for line in *native_lines {
                sink.feed(crate::turn::live::Stream::Stdout, line);
            }
            assert!(sink.failed.is_none(), "{harness:?}");
            sink.writer.ended("replied").expect("end");
            index::append(
                &run,
                "rev",
                &index::Line::End(End {
                    turn_id: turn_id.clone(),
                    ended_at: "2026-11-14T00:00:01Z".into(),
                    outcome: "replied".into(),
                }),
            )
            .expect("end line");

            for native in [false, true] {
                let req = LogsRequest {
                    agent: "rev".into(),
                    turn: Some(turn_id.clone()),
                    follow: false,
                    after: None,
                    native,
                };
                let (mut logs, _) = first_look(&dir, &req).expect("open");
                let mut emitted = Vec::new();
                loop {
                    let page = logs.read(None).expect("read");
                    if page.is_empty() {
                        break;
                    }
                    emitted.extend(page);
                }
                let started: Vec<_> = emitted
                    .iter()
                    .filter(|l| l.event().kind == "tool.started")
                    .collect();
                assert_eq!(started.len(), 2, "{harness:?} native={native}");
                for line in &started {
                    assert_eq!(line.event().data["summary"], "");
                }
                let ndjson = emitted
                    .iter()
                    .map(|l| serde_json::to_string(l).expect("json"))
                    .collect::<Vec<_>>()
                    .join("\n");
                for secret in secrets {
                    assert!(
                        !ndjson.contains(secret),
                        "{harness:?} native={native} leaked {secret:?} via agents logs: {ndjson}"
                    );
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn agents_logs_never_exposes_secrets_from_codex_exec_or_native_fallbacks() {
        let secrets = [
            concat!("Bearer s", "k-live-auth-secret-999"),
            "X-Amz-Signature=abcdef0123456789deadbeef",
            "api_key=sk_live_signed_url_secret",
        ];
        let cases: &[(mdkg_session::Harness, &[(crate::turn::live::Stream, &str)])] = &[
            (
                mdkg_session::Harness::Codex,
                &[
                    (crate::turn::live::Stream::Stderr, "--------"),
                    (crate::turn::live::Stream::Stderr, "session id: cs"),
                    (crate::turn::live::Stream::Stderr, "--------"),
                    (
                        crate::turn::live::Stream::Stderr,
                        concat!(
                            r#"exec bash -lc 'curl -H "Authorization: Bearer s"#,
                            r#"k-live-auth-secret-999" https://bucket.example.invalid?X-Amz-Signature=abcdef0123456789deadbeef'"#
                        ),
                    ),
                    (crate::turn::live::Stream::Stderr, "exec"),
                    (crate::turn::live::Stream::Stderr, "/opt/custom/fish -c '"),
                    (
                        crate::turn::live::Stream::Stderr,
                        "  curl https://bucket.example.invalid?api_key=sk_live_signed_url_secret",
                    ),
                    (crate::turn::live::Stream::Stderr, "' succeeded in 12ms:"),
                    (
                        crate::turn::live::Stream::Stderr,
                        concat!("COMMAND_STDOUT_LEAK=Bearer s", "k-live-auth-secret-999"),
                    ),
                    (
                        crate::turn::live::Stream::Stderr,
                        "ENV_DUMP_LEAK=api_key=sk_live_signed_url_secret",
                    ),
                    (crate::turn::live::Stream::Stderr, "thinking"),
                    (
                        crate::turn::live::Stream::Stderr,
                        concat!("AFTER_THINKING_LEAK=Bearer s", "k-live-auth-secret-999"),
                    ),
                    (crate::turn::live::Stream::Stderr, "--------"),
                    (
                        crate::turn::live::Stream::Stderr,
                        "AFTER_DIVIDER_LEAK=api_key=sk_live_signed_url_secret",
                    ),
                    (crate::turn::live::Stream::Stderr, "error"),
                    (
                        crate::turn::live::Stream::Stderr,
                        "AFTER_ERROR_LEAK=X-Amz-Signature=abcdef0123456789deadbeef",
                    ),
                    (crate::turn::live::Stream::Stderr, "tokens used"),
                    (
                        crate::turn::live::Stream::Stderr,
                        concat!("AFTER_TOKENS_LEAK=Bearer s", "k-live-auth-secret-999"),
                    ),
                    (
                        crate::turn::live::Stream::Stderr,
                        "python3 -c 'fail' exited 1 in 2.4s:",
                    ),
                    (
                        crate::turn::live::Stream::Stderr,
                        "POST_EXIT_OUTPUT=X-Amz-Signature=abcdef0123456789deadbeef",
                    ),
                ],
            ),
            (
                mdkg_session::Harness::Claude,
                &[
                    (
                        crate::turn::live::Stream::Stdout,
                        r#"{"type":"assistant","message":{"content":[{"type":"server_tool_use","id":"t3","name":"WebFetch","input":{"url":"https://bucket.example.invalid/item?api_key=sk_live_signed_url_secret"}}]}}"#,
                    ),
                    (
                        crate::turn::live::Stream::Stdout,
                        concat!(
                            r#"{"type":"stream_event","event":{"delta":{"partial_json":"Authorization: Bearer s"#,
                            r#"k-live-auth-secret-999"}}}"#
                        ),
                    ),
                    (
                        crate::turn::live::Stream::Stdout,
                        concat!(
                            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","input":{"command":"Bearer s"#,
                            r#"k-live-auth-secret-999"#
                        ),
                    ),
                ],
            ),
            (
                mdkg_session::Harness::OpenCode,
                &[
                    (
                        crate::turn::live::Stream::Stdout,
                        concat!(
                            r#"{"type":"tool_call","sessionID":"ses","part":{"type":"tool","callID":"c3","tool":"bash","state":{"status":"running","input":{"command":"curl -H 'Authorization: Bearer s"#,
                            r#"k-live-auth-secret-999' https://api.example.invalid"}}}}"#
                        ),
                    ),
                    (
                        crate::turn::live::Stream::Stdout,
                        r#"{"type":"tool_use","part":{"state":{"input":{"url":"https://bucket.example.invalid?X-Amz-Signature=abcdef0123456789deadbeef"#,
                    ),
                ],
            ),
        ];

        for (harness, native_lines) in cases {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-logs-fallback-{}-{}",
                harness.as_str(),
                uuid::Uuid::now_v7()
            ));
            std::fs::create_dir_all(&dir).expect("dir");
            crate::test_git::init(&dir, "main");
            let run = state::run_dir(&dir).expect("run dir");
            let turn_id = uuid::Uuid::now_v7().to_string();
            index::append(
                &run,
                "rev",
                &index::Line::Start(Start {
                    turn_id: turn_id.clone(),
                    number: 1,
                    files: "turn-1".into(),
                    started_at: "2026-11-14T00:00:00Z".into(),
                    supervisor_id: None,
                    host: "here".into(),
                    pid: std::process::id(),
                    pid_started_at: None,
                    pid_start_token: None,
                    cause: None,
                    session_start: None,
                }),
            )
            .expect("start");
            let writer = journal::Writer::create(&run, "rev", &turn_id, 1).expect("journal");
            let mut sink = crate::turn::live::Sink {
                writer,
                parser: crate::turn::live::Parser::new(*harness),
                failed: None,
            };
            for (stream, line) in *native_lines {
                sink.feed(*stream, line);
            }
            sink.finish();
            assert!(sink.failed.is_none(), "{harness:?}");
            sink.writer.ended("replied").expect("end");
            index::append(
                &run,
                "rev",
                &index::Line::End(End {
                    turn_id: turn_id.clone(),
                    ended_at: "2026-11-14T00:00:01Z".into(),
                    outcome: "replied".into(),
                }),
            )
            .expect("end line");

            for native in [false, true] {
                let req = LogsRequest {
                    agent: "rev".into(),
                    turn: Some(turn_id.clone()),
                    follow: false,
                    after: None,
                    native,
                };
                let (mut logs, _) = first_look(&dir, &req).expect("open");
                let mut emitted = Vec::new();
                loop {
                    let page = logs.read(None).expect("read");
                    if page.is_empty() {
                        break;
                    }
                    emitted.extend(page);
                }
                let ndjson = emitted
                    .iter()
                    .map(|l| serde_json::to_string(l).expect("json"))
                    .collect::<Vec<_>>()
                    .join("\n");
                for secret in secrets {
                    assert!(
                        !ndjson.contains(secret),
                        "{harness:?} native={native} leaked {secret:?} via agents logs: {ndjson}"
                    );
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
