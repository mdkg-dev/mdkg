//! A turn's live output: each harness's native output, line by line,
//! normalized to turn output events as the launcher reads it, beside the
//! post-turn reading in [`crate::parse`].
//!
//! - Claude: its `stream-json` lines: `assistant` text and `tool_use`,
//!   `user` `tool_result`, and the final `result` with its usage.
//! - Codex: run without `--json`, so its stderr progress, as `status`; its
//!   stderr header (session, model, effort) and `tokens used` footer as
//!   `usage`; and its `-o` reply at the end, as `text`. It reports no
//!   tools (`output.tools` is false).
//! - OpenCode: its `--format json` events: text parts, tool parts, and
//!   each step's `tokens` and `cost`, summed.
//!
//! A line no mapping covers is a `native` event, which readers show only
//! when asked; a stderr line is a `status`. Claude's and OpenCode's
//! stderr status names only the line's class, from fixed constants, and
//! its length and line number: never its text (docs/design/stderr-status.md).
//! Output text is the agent's and untrusted; on an API-key turn it's the
//! redacted text the launcher wrote.
//!
//! [`Tailer`] reads the turn's stdout and stderr files as they grow, in
//! the order it finds their lines, and appends every event to the journal,
//! so the journal is the one source every reader tails.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use mdkg_session::Harness;
use mdkg_session::journal;

/// The longest text an event carries; the rest is cut, marked.
const MAX_TEXT: usize = 64 * 1024;
/// The longest session id, model or effort name a usage event keeps.
const MAX_ID: usize = 200;
/// How often the tailer looks at the turn's files.
const POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// What each harness's live output can carry: a type it can't produce is
/// named here, never left out silently.
pub fn capabilities(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Claude => &["output.text", "output.tools", "output.usage"],
        Harness::Codex => &["output.text", "output.usage"],
        Harness::OpenCode => &["output.text", "output.tools", "output.usage"],
    }
}

/// A tool's class (`mcp`, `shell`, `edit`, `read` or `other`), from its
/// name.
pub fn tool_class(harness: Harness, name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("mcp__") || (harness == Harness::OpenCode && lower.contains("mdkg_")) {
        return "mcp";
    }
    match lower.as_str() {
        "bash" | "shell" | "exec" | "local_shell" => "shell",
        "edit" | "multiedit" | "write" | "notebookedit" | "patch" | "apply_patch" => "edit",
        "read" | "glob" | "grep" | "ls" | "list" | "webfetch" | "websearch" => "read",
        _ => "other",
    }
}

/// A cost in dollars to the micro-dollar: a difference of two running
/// totals carries no float noise.
fn micro(usd: f64) -> f64 {
    (usd * 1e6).round() / 1e6
}

fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Safe structural metadata kept for native/unrecognized harness events so
/// raw tool inputs, command arguments, or secret-bearing payloads are never
/// persisted into durable journals.
fn native_metadata(event: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(obj) = event.as_object() {
        for key in [
            "type",
            "subtype",
            "id",
            "name",
            "tool",
            "call_id",
            "callID",
            "tool_use_id",
            "session_id",
            "sessionID",
            "model",
            "status",
        ] {
            if let Some(val) = obj.get(key).and_then(Value::as_str) {
                out.insert(key.into(), Value::String(cut(val, MAX_ID)));
            }
        }
        if let Some(part) = obj.get("part").and_then(Value::as_object) {
            let mut p = serde_json::Map::new();
            for key in ["type", "id", "tool", "callID", "status"] {
                if let Some(val) = part.get(key).and_then(Value::as_str) {
                    p.insert(key.into(), Value::String(cut(val, MAX_ID)));
                }
            }
            if let Some(status) = part
                .get("state")
                .and_then(|s| s.get("status"))
                .and_then(Value::as_str)
            {
                p.insert("status".into(), Value::String(cut(status, MAX_ID)));
            }
            if !p.is_empty() {
                out.insert("part".into(), Value::Object(p));
            }
        }
    }
    Value::Object(out)
}

/// The most bytes of a Claude or OpenCode stderr line's header the
/// classifier reads, after its leading spaces and tabs.
const STDERR_HEADER: usize = 128;

/// The Node.js warning names a `(node:N)` stderr line's `kind` may carry:
/// only these constants, never the line's own bytes. Adding one is a code
/// change.
const NODE_WARNINGS: [&str; 9] = [
    "DeprecationWarning",
    "ExperimentalWarning",
    "MaxListenersExceededWarning",
    "TimeoutOverflowWarning",
    "TimeoutNegativeWarning",
    "SecurityWarning",
    "UnhandledPromiseRejectionWarning",
    "PromiseRejectionHandledWarning",
    "Warning",
];

/// OpenCode's log levels, as its stderr log lines start.
const OPENCODE_LEVELS: [&str; 4] = ["DEBUG", "INFO", "WARN", "ERROR"];

/// The class of a Claude or OpenCode stderr line, from its header alone
/// (docs/design/stderr-status.md). Every string it carries is a constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StderrClass {
    /// A Node.js `(node:N)` warning, with its listed name when it has one.
    RuntimeWarning(Option<&'static str>),
    /// An `Error:` or `error:` line.
    HarnessError,
    /// An OpenCode log line, with its level.
    HarnessLog(&'static str),
    /// Anything else.
    Unrecognized,
}

impl StderrClass {
    fn name(self) -> &'static str {
        match self {
            Self::RuntimeWarning(_) => "runtime_warning",
            Self::HarnessError => "harness_error",
            Self::HarnessLog(_) => "harness_log",
            Self::Unrecognized => "unrecognized",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::RuntimeWarning(_) => "harness runtime warning on stderr",
            Self::HarnessError => "harness reported an error on stderr",
            Self::HarnessLog(_) => "harness log line on stderr",
            Self::Unrecognized => "harness wrote unrecognized stderr",
        }
    }
}

/// The length of the run of bytes at the start of `b` that `ok` accepts,
/// if it is `min` to `max` long.
fn run_of(b: &[u8], min: usize, max: usize, ok: impl Fn(u8) -> bool) -> Option<usize> {
    let n = b.iter().take(max + 1).take_while(|c| ok(**c)).count();
    (min..=max).contains(&n).then_some(n)
}

/// Row 1: `(node:<1-10 digits>) `, an optional `[<1-40 of A-Z 0-9 _>] `,
/// then a NAME. A NAME, up to its first `:` or space, that holds an ESC or
/// a CR fails closed (none), as does a NAME cut short by the header cap.
/// A listed NAME followed by `:` gives its `kind`.
fn node_warning(h: &[u8], truncated: bool) -> Option<StderrClass> {
    let rest = h.strip_prefix(b"(node:")?;
    let digits = run_of(rest, 1, 10, |c| c.is_ascii_digit())?;
    let mut name = rest[digits..].strip_prefix(b") ")?;
    if let Some(code) = name.strip_prefix(b"[")
        && let Some(n) = run_of(code, 1, 40, |c| {
            c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_'
        })
        && let Some(after) = code[n..].strip_prefix(b"] ")
    {
        name = after;
    }
    let candidate = match name.iter().position(|c| matches!(c, b':' | b' ')) {
        Some(end) => &name[..end],
        None if truncated => return None,
        None => name,
    };
    if candidate.iter().any(|c| matches!(c, 0x1b | b'\r')) {
        return None;
    }
    let kind = NODE_WARNINGS.into_iter().find(|k| {
        name.strip_prefix(k.as_bytes())
            .is_some_and(|after| after.first() == Some(&b':'))
    });
    Some(StderrClass::RuntimeWarning(kind))
}

/// Row 3, OpenCode only: a level, one or two spaces, `DDDD-DD-DD`, then
/// `T` or a space.
fn opencode_log(h: &[u8]) -> Option<StderrClass> {
    let level = OPENCODE_LEVELS
        .into_iter()
        .find(|l| h.starts_with(l.as_bytes()))?;
    let rest = &h[level.len()..];
    let spaces = run_of(rest, 1, 2, |c| c == b' ')?;
    let date = rest.get(spaces..spaces + 11)?;
    let shape = date.iter().enumerate().all(|(i, c)| match i {
        4 | 7 => *c == b'-',
        10 => matches!(c, b'T' | b' '),
        _ => c.is_ascii_digit(),
    });
    shape.then_some(StderrClass::HarnessLog(level))
}

/// The class of a stderr line that isn't blank, from at most
/// [`STDERR_HEADER`] bytes after its leading spaces and tabs; nothing after
/// a class's header is read. The first row that matches wins.
fn stderr_class(harness: Harness, line: &str) -> StderrClass {
    let b = line.as_bytes();
    let start = b
        .iter()
        .position(|c| !matches!(c, b' ' | b'\t'))
        .unwrap_or(b.len());
    let rest = &b[start..];
    let h = &rest[..rest.len().min(STDERR_HEADER)];
    if let Some(class) = node_warning(h, rest.len() > h.len()) {
        return class;
    }
    if h.starts_with(b"Error:") || h.starts_with(b"error:") {
        return StderrClass::HarnessError;
    }
    if harness == Harness::OpenCode
        && let Some(class) = opencode_log(h)
    {
        return class;
    }
    StderrClass::Unrecognized
}

/// A Claude or OpenCode stderr line's `status` data: its class's constants
/// and two counts, the decoded line's UTF-8 length (`bytes`) and its
/// 1-based number in the stderr stream (`line`). No byte of the line.
fn stderr_status(class: StderrClass, bytes: u64, line: u64) -> Value {
    let mut data = json!({
        "text": class.text(),
        "source": "stderr",
        "class": class.name(),
        "bytes": bytes,
        "line": line,
    });
    match class {
        StderrClass::RuntimeWarning(Some(kind)) => data["kind"] = kind.into(),
        StderrClass::HarnessLog(level) => data["level"] = level.into(),
        _ => {}
    }
    data
}

/// Fixed status text emitted when a structured JSON stream (Claude or OpenCode)
/// yields an unfinished or malformed line, so raw partial tool-call arguments
/// are never persisted into durable journals.
const MALFORMED_STRUCTURED_OUTPUT: &str = "malformed structured output";

/// Safe allowlisted metadata kept for Claude `rate_limit_event` native records.
fn rate_limit_native(event: &Value) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("type".into(), Value::String("rate_limit_event".into()));
    if let Some(info) = event.get("rate_limit_info").and_then(Value::as_object) {
        let mut clean = serde_json::Map::new();
        for key in [
            "status",
            "rateLimitType",
            "overageStatus",
            "overageDisabledReason",
        ] {
            if let Some(val) = info.get(key).and_then(Value::as_str) {
                clean.insert(key.into(), Value::String(cut(val, MAX_ID)));
            }
        }
        for key in ["resetsAt", "overageResetsAt", "utilization"] {
            if let Some(val) = info.get(key).filter(|v| v.is_number()) {
                clean.insert(key.into(), val.clone());
            }
        }
        if let Some(val) = info.get("isUsingOverage").and_then(Value::as_bool) {
            clean.insert("isUsingOverage".into(), Value::Bool(val));
        }
        if let Some(unified) = info.get("unifiedWindows").and_then(Value::as_object) {
            let mut windows = serde_json::Map::new();
            for (name, w) in unified {
                if let Some(w_obj) = w.as_object() {
                    let mut cw = serde_json::Map::new();
                    if let Some(u) = w_obj.get("utilization").filter(|v| v.is_number()) {
                        cw.insert("utilization".into(), u.clone());
                    }
                    if let Some(r) = w_obj.get("resetsAt").filter(|v| v.is_number()) {
                        cw.insert("resetsAt".into(), r.clone());
                    }
                    if let Some(s) = w_obj.get("status").and_then(Value::as_str) {
                        cw.insert("status".into(), Value::String(cut(s, MAX_ID)));
                    }
                    if !cw.is_empty() {
                        windows.insert(cut(name, MAX_ID), Value::Object(cw));
                    }
                }
            }
            if !windows.is_empty() {
                clean.insert("unifiedWindows".into(), Value::Object(windows));
            }
        }
        if !clean.is_empty() {
            out.insert("rate_limit_info".into(), Value::Object(clean));
        }
    }
    if let Some(session_id) = event.get("session_id").and_then(Value::as_str) {
        out.insert("session_id".into(), Value::String(cut(session_id, MAX_ID)));
    }
    Value::Object(out)
}

fn has_duration_suffix(rest: &str) -> bool {
    let rest = rest.trim_end_matches(':').trim();
    !rest.is_empty()
        && rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && (rest.ends_with("ms") || rest.ends_with('s') || rest.ends_with('m'))
        && rest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'm' | b's' | b'h' | b' '))
}

/// Whether a Codex stderr line is an exec completion echo (`<cmd> succeeded in
/// <dur>:` or `<cmd> exited <code > in <dur>:`), regardless of shell path prefix.
fn is_codex_exec_completion(trimmed: &str) -> bool {
    if let Some((_, rest)) = trimmed.rsplit_once(" succeeded in ")
        && has_duration_suffix(rest)
    {
        return true;
    }
    if let Some((_, rest)) = trimmed.rsplit_once(" exited ")
        && let Some((code, dur)) = rest.split_once(" in ")
        && !code.is_empty()
        && code
            .trim_start_matches('-')
            .bytes()
            .all(|b| b.is_ascii_digit())
        && has_duration_suffix(dur)
    {
        return true;
    }
    false
}

/// Returns the canonical static label when a Codex stderr line is a known
/// structural section marker.
fn codex_section_marker(trimmed: &str) -> Option<&'static str> {
    match trimmed {
        "thinking" => Some("thinking"),
        "codex" => Some("codex"),
        "user" => Some("user"),
        "mcp" => Some("mcp"),
        "file update" => Some("file update"),
        "apply_patch" => Some("apply_patch"),
        "error" => Some("error"),
        _ => None,
    }
}

/// Whether a Codex stderr line after the header echoes a raw shell command.
fn is_codex_shell_echo(trimmed: &str) -> bool {
    [
        "bash -lc ",
        "bash -c ",
        "/bin/bash -lc ",
        "/bin/bash -c ",
        "sh -c ",
        "sh -lc ",
        "/bin/sh -c ",
        "/bin/sh -lc ",
        "zsh -lc ",
        "zsh -c ",
        "/bin/zsh -lc ",
        "/bin/zsh -c ",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
        || is_codex_exec_completion(trimmed)
}

/// A part summed over OpenCode's steps: none before the first step,
/// `Some(None)` once a step left it out.
type Sum<T> = Option<Option<T>>;

/// Adds one step's `n` to `sum`; a step without it makes the sum
/// incomplete for the rest of the turn.
fn add<T: std::ops::Add<Output = T> + Copy>(sum: &mut Sum<T>, n: Option<T>) {
    *sum = Some(match (*sum, n) {
        (None, n) => n,
        (Some(Some(a)), Some(b)) => Some(a + b),
        _ => None,
    });
}

/// One normalized event: its type and data.
pub type Out = (&'static str, Value);

/// A harness's live parser for one turn.
#[derive(Debug)]
pub struct Parser {
    harness: Harness,
    /// Tool calls started and not ended: id to (class, name).
    tools: BTreeMap<String, (&'static str, String)>,
    /// Codex printed `tokens used`; its count is next.
    codex_tokens: bool,
    /// Permanent per-turn latch set once Codex enters an `exec` block:
    /// command output shares stderr and can forge dividers or headings, so
    /// raw lines stay suppressed for the rest of the turn.
    codex_in_exec: bool,
    /// Latest candidate total from a `tokens used` + integer pair on Codex
    /// stderr; cleared on any subsequent non-empty stderr line and emitted
    /// only at stream end (`finish`), matching `parse.rs`'s final-footer
    /// invariant.
    codex_pending_tokens: Option<u64>,
    /// OpenCode's usage so far, summed over its steps: none before its
    /// first step, `Some(None)` once a step left the part out (the sum
    /// is then incomplete, so unknown).
    input: Sum<u64>,
    output: Sum<u64>,
    cache_read: Sum<u64>,
    cost: Sum<f64>,
    cache_creation: Sum<u64>,
    /// Claude's last limit reading this turn, for its usage event.
    limit: Option<super::limit::Reading>,
    /// The session the turn resumes and its kept totals, advanced by each
    /// usage reading: what a running total's share is taken from.
    seed: super::usage::Seed,
    /// The session id the harness printed: Codex's header, OpenCode's
    /// `sessionID` (Claude's is on its result).
    session: Option<String>,
    /// The model and effort the harness's own output names.
    ran: super::usage::Ran,
    /// Codex's header rules (`--------`) seen: its fields are between the
    /// first two.
    codex_rules: u8,
    /// Stderr lines read so far, blank ones too: a stderr status's `line`.
    stderr_lines: u64,
}

impl Parser {
    /// A parser for a turn with no session to resume and no totals kept.
    pub fn new(harness: Harness) -> Self {
        Self::seeded(super::usage::Seed::fresh(harness))
    }

    /// A parser whose running totals are taken from `seed`.
    pub fn seeded(seed: super::usage::Seed) -> Self {
        Self {
            harness: seed.harness,
            tools: BTreeMap::new(),
            codex_tokens: false,
            codex_in_exec: false,
            codex_pending_tokens: None,
            input: None,
            output: None,
            cache_read: None,
            cost: None,
            cache_creation: None,
            limit: None,
            seed,
            session: None,
            ran: super::usage::Ran::default(),
            codex_rules: 0,
            stderr_lines: 0,
        }
    }

    /// Replays a finished turn's `.stdout` and `.stderr` files through a
    /// seeded parser, flushing `finish()` at EOF, and returns its last usage
    /// event together with the model and effort named by the output.
    pub fn replay_files(
        seed: super::usage::Seed,
        stem: &Path,
    ) -> (Option<Value>, super::usage::Ran) {
        let mut parser = Self::seeded(seed);
        let mut last = None;
        for (stream, ext) in [(Stream::Stdout, "stdout"), (Stream::Stderr, "stderr")] {
            let text = std::fs::read(stem.with_extension(ext)).unwrap_or_default();
            for line in String::from_utf8_lossy(&text).lines() {
                for (kind, data) in parser.line(stream, line) {
                    if kind == "usage" {
                        last = Some(data);
                    }
                }
            }
        }
        for (kind, data) in parser.finish() {
            if kind == "usage" {
                last = Some(data);
            }
        }
        let ran = parser.ran().clone();
        (last, ran)
    }

    /// The model and effort the harness's output named so far.
    pub fn ran(&self) -> &super::usage::Ran {
        &self.ran
    }

    /// Flushes deferred end-of-stream events (such as Codex's final
    /// `tokens used` footer) once the harness streams reach EOF.
    pub fn finish(&mut self) -> Vec<Out> {
        let mut out = Vec::new();
        if self.harness == Harness::Codex
            && let Some(total) = self.codex_pending_tokens.take()
        {
            out.push(self.codex_usage(total));
        }
        out
    }

    fn codex_usage(&mut self, total: u64) -> Out {
        use super::usage::{REPORTED, set};
        // The count is the session's running total: the turn's is
        // its share.
        let mut data = super::usage::blank(Harness::Codex);
        let session = self.session.clone();
        let (turn, why) = self
            .seed
            .share(session.as_deref(), Some(total), |p| p.session_total_tokens);
        set(&mut data, "total_tokens", json!(turn), why);
        set(&mut data, "session_total_tokens", json!(total), REPORTED);
        if let Some(session) = session {
            set(&mut data, "session_id", json!(session), REPORTED);
        }
        self.usage(data)
    }

    /// A usage event: `data` with the limit reading, its totals the start
    /// of the next reading's share.
    fn usage(&mut self, mut data: Value) -> Out {
        let (limit, limit_reason) = self.limit();
        data["limit"] = limit;
        data["limit_reason"] = limit_reason;
        self.seed.advance(super::usage::prior_of(&data));
        ("usage", data)
    }

    /// A usage event's `limit` and `limit_reason`: the last reading, or
    /// null and why there's none (never left out).
    fn limit(&self) -> (Value, Value) {
        match &self.limit {
            Some(r) => (serde_json::to_value(r).unwrap_or(Value::Null), Value::Null),
            None => (Value::Null, super::limit::none_reason(self.harness).into()),
        }
    }

    /// The events one line gives.
    pub fn line(&mut self, stream: Stream, line: &str) -> Vec<Out> {
        if stream == Stream::Stderr {
            self.stderr_lines = self.stderr_lines.saturating_add(1);
        }
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            return Vec::new();
        }
        match (self.harness, stream) {
            (Harness::Codex, Stream::Stderr) => self.codex(line),
            // Codex's stdout is its reply on a key turn: never its header
            // or footer, whatever the reply says (as parse.rs reads them).
            (Harness::Codex, Stream::Stdout) => {
                vec![("status", json!({"text": cut(line, MAX_TEXT)}))]
            }
            // Claude's and OpenCode's stderr: its class only, never its
            // bytes (docs/design/stderr-status.md).
            (harness, Stream::Stderr) => {
                let bytes = u64::try_from(line.len()).unwrap_or(u64::MAX);
                let class = stderr_class(harness, line);
                vec![("status", stderr_status(class, bytes, self.stderr_lines))]
            }
            (Harness::Claude, Stream::Stdout) => self.claude(line),
            (Harness::OpenCode, Stream::Stdout) => self.opencode(line),
        }
    }

    fn native(&self, event: Value) -> Out {
        ("native", json!({"harness": self.harness, "event": event}))
    }

    fn claude(&mut self, line: &str) -> Vec<Out> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return vec![("status", json!({"text": MALFORMED_STRUCTURED_OUTPUT}))];
        };
        let content = v
            .pointer("/message/content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        match v.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                for block in &content {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                out.push(("text", json!({"text": cut(text, MAX_TEXT)})));
                            }
                        }
                        Some("tool_use") => {
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let class = tool_class(Harness::Claude, &name);
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty());
                            if let Some(id) = id {
                                self.tools.insert(id.into(), (class, name.clone()));
                            }
                            // Never persist raw tool argument substrings into durable journals:
                            // emit tool metadata only while keeping the schema's `summary` key.
                            out.push((
                                "tool.started",
                                json!({"class": class, "name": name, "call_id": id,
                                    "summary": ""}),
                            ));
                        }
                        _ => out.push(self.native(native_metadata(block))),
                    }
                }
            }
            Some("user") => {
                for block in &content {
                    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                        out.push(self.native(native_metadata(block)));
                        continue;
                    }
                    let id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let (class, name) = self.tools.remove(id).unwrap_or(("other", String::new()));
                    let ok = block.get("is_error").and_then(Value::as_bool) != Some(true);
                    let call_id = Some(id).filter(|id| !id.is_empty());
                    out.push((
                        "tool.ended",
                        json!({"class": class, "name": name, "call_id": call_id, "ok": ok}),
                    ));
                }
            }
            Some("result") => {
                use super::usage::{REPORTED, set};
                let n = |key: &str| v.pointer(&format!("/usage/{key}")).and_then(Value::as_u64);
                let mut data = super::usage::blank(Harness::Claude);
                // The tokens are this turn's own; the cost is the session's
                // running total, so the turn's is its share.
                for (part, key) in [
                    ("input_tokens", "input_tokens"),
                    ("output_tokens", "output_tokens"),
                    ("cache_read_tokens", "cache_read_input_tokens"),
                    ("cache_creation_tokens", "cache_creation_input_tokens"),
                ] {
                    if let Some(count) = n(key) {
                        set(&mut data, part, count.into(), REPORTED);
                    }
                }
                let session = v.get("session_id").and_then(Value::as_str);
                let total = v.get("total_cost_usd").and_then(Value::as_f64);
                let (cost, why) = self.seed.share(session, total, |p| p.session_cost_usd);
                set(&mut data, "cost_usd", json!(cost.map(micro)), why);
                if let Some(total) = total {
                    set(&mut data, "session_cost_usd", json!(total), REPORTED);
                }
                if let Some(session) = session {
                    set(
                        &mut data,
                        "session_id",
                        json!(cut(session, MAX_ID)),
                        REPORTED,
                    );
                }
                out.push(self.usage(data));
                if v.get("is_error").and_then(Value::as_bool) == Some(true) {
                    let what = v.get("subtype").and_then(Value::as_str).unwrap_or("error");
                    out.push((
                        "error",
                        json!({"text": format!("Claude ended the turn with {what}")}),
                    ));
                }
            }
            Some("rate_limit_event") => {
                // Still a native event; its reading goes in the next usage.
                if let Some(r) = super::limit::claude_event(&v) {
                    self.limit = Some(r);
                }
                out.push(self.native(rate_limit_native(&v)));
            }
            Some("system") => {
                // Still a native event; its init names the model.
                if v.get("subtype").and_then(Value::as_str) == Some("init")
                    && let Some(model) = v.get("model").and_then(Value::as_str)
                {
                    self.ran.model = Some(cut(model, MAX_ID));
                }
                out.push(self.native(native_metadata(&v)));
            }
            _ => out.push(self.native(native_metadata(&v))),
        }
        out
    }

    fn codex(&mut self, line: &str) -> Vec<Out> {
        let trimmed = line.trim();
        // Any subsequent non-empty stderr line invalidates an earlier
        // `tokens used` candidate so forged mid-exec footers cannot poison
        // usage or advance the session seed before stream EOF.
        self.codex_pending_tokens = None;
        if self.codex_tokens {
            self.codex_tokens = false;
            if let Ok(total) = trimmed.replace(',', "").parse::<u64>() {
                self.codex_pending_tokens = Some(total);
                return Vec::new();
            }
        }
        if trimmed == "tokens used" {
            self.codex_tokens = true;
            return Vec::new();
        }
        // Once an exec block starts, command stdout/stderr shares the same
        // stderr stream and can forge dividers (`--------`), section headings,
        // or `tokens used`. Keep raw-line suppression active for the rest of
        // the turn and emit only fixed structural markers (plus parsed integer
        // usage counts above).
        if self.codex_in_exec {
            if trimmed == "exec" || trimmed.starts_with("exec ") || trimmed.starts_with("exec\t") {
                return vec![("status", json!({"text": "exec"}))];
            }
            if let Some(marker) = codex_section_marker(trimmed) {
                return vec![("status", json!({"text": marker}))];
            }
            return Vec::new();
        }
        // Its header, between the first two rules, names the session, the
        // model and the effort.
        if line.starts_with("--------") && self.codex_rules < 2 {
            self.codex_rules = self.codex_rules.saturating_add(1);
        } else if self.codex_rules == 1
            && let Some((key, value)) = line.split_once(':')
        {
            let value = Some(cut(value.trim(), MAX_ID)).filter(|v| !v.is_empty());
            match key {
                "session id" => self.session = value,
                "model" => self.ran.model = value,
                "reasoning effort" => self.ran.effort = value,
                _ => {}
            }
        } else if trimmed == "exec"
            || trimmed.starts_with("exec ")
            || trimmed.starts_with("exec\t")
            || (self.codex_rules >= 2 && is_codex_shell_echo(trimmed))
        {
            self.codex_in_exec = true;
            return vec![("status", json!({"text": "exec"}))];
        }
        vec![("status", json!({"text": cut(line, MAX_TEXT)}))]
    }

    fn opencode(&mut self, line: &str) -> Vec<Out> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return vec![("status", json!({"text": MALFORMED_STRUCTURED_OUTPUT}))];
        };
        let part = v.get("part");
        if let Some(session) = v.get("sessionID").and_then(Value::as_str) {
            self.session = Some(cut(session, MAX_ID));
        }
        let mut out = Vec::new();
        match v.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.and_then(|p| p.get("text")).and_then(Value::as_str) {
                    out.push(("text", json!({"text": cut(text, MAX_TEXT)})));
                }
            }
            Some("tool_use") | Some("tool") => {
                let name = part
                    .and_then(|p| p.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let id = part
                    .and_then(|p| p.get("callID").or_else(|| p.get("id")))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let state = part.and_then(|p| p.get("state"));
                let status = state
                    .and_then(|s| s.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                let class = tool_class(Harness::OpenCode, &name);
                let call_id = Some(id.as_str()).filter(|id| !id.is_empty());
                if !self.tools.contains_key(&id) {
                    self.tools.insert(id.clone(), (class, name.clone()));
                    // Never persist raw tool argument substrings into durable journals:
                    // emit tool metadata only while keeping the schema's `summary` key.
                    out.push((
                        "tool.started",
                        json!({"class": class, "name": name, "call_id": call_id,
                            "summary": ""}),
                    ));
                }
                if matches!(status, "completed" | "error") {
                    self.tools.remove(&id);
                    out.push((
                        "tool.ended",
                        json!({"class": class, "name": name, "call_id": call_id,
                            "ok": status == "completed"}),
                    ));
                }
            }
            Some("step_finish") => {
                let tokens = part.and_then(|p| p.get("tokens"));
                add(
                    &mut self.input,
                    tokens.and_then(|t| t.get("input")).and_then(Value::as_u64),
                );
                add(
                    &mut self.output,
                    tokens.and_then(|t| t.get("output")).and_then(Value::as_u64),
                );
                add(
                    &mut self.cache_read,
                    tokens
                        .and_then(|t| t.pointer("/cache/read"))
                        .and_then(Value::as_u64),
                );
                add(
                    &mut self.cache_creation,
                    tokens
                        .and_then(|t| t.pointer("/cache/write"))
                        .and_then(Value::as_u64),
                );
                add(
                    &mut self.cost,
                    part.and_then(|p| p.get("cost")).and_then(Value::as_f64),
                );
                // Its steps' counts and costs are this turn's own; a part
                // some step left out stays null and unknown.
                use super::usage::{REPORTED, set};
                let mut data = super::usage::blank(Harness::OpenCode);
                for (part, value) in [
                    ("input_tokens", self.input.flatten().map(Value::from)),
                    ("output_tokens", self.output.flatten().map(Value::from)),
                    (
                        "cache_read_tokens",
                        self.cache_read.flatten().map(Value::from),
                    ),
                    (
                        "cache_creation_tokens",
                        self.cache_creation.flatten().map(Value::from),
                    ),
                    ("cost_usd", self.cost.flatten().map(|c| json!(micro(c)))),
                    ("session_id", self.session.clone().map(Value::from)),
                ] {
                    if let Some(value) = value {
                        set(&mut data, part, value, REPORTED);
                    }
                }
                out.push(self.usage(data));
            }
            Some("error") => {
                let text = v
                    .pointer("/error/data/message")
                    .or_else(|| v.pointer("/error/name"))
                    .and_then(Value::as_str)
                    .unwrap_or("OpenCode reported an error");
                out.push(("error", json!({"text": cut(text, MAX_TEXT)})));
            }
            _ => out.push(self.native(native_metadata(&v))),
        }
        out
    }
}

/// The journal and the parser, which only the tailer uses while the
/// harness runs.
#[derive(Debug)]
pub struct Sink {
    pub writer: journal::Writer,
    pub parser: Parser,
    /// The first journal write that failed; journaling stops there, and
    /// the turn goes on.
    pub failed: Option<mdkg_session::RunError>,
}

impl Sink {
    pub fn feed(&mut self, stream: Stream, line: &str) {
        if self.failed.is_some() {
            return;
        }
        if let Err(e) = crate::seam::output(&mut self.writer, self.parser.line(stream, line)) {
            self.failed = Some(e);
        }
    }

    pub fn finish(&mut self) {
        if self.failed.is_some() {
            return;
        }
        if let Err(e) = crate::seam::output(&mut self.writer, self.parser.finish()) {
            self.failed = Some(e);
        }
    }
}

/// One of the turn's files, read as it grows.
struct Follow {
    path: PathBuf,
    stream: Stream,
    file: Option<File>,
    offset: u64,
    pending: Vec<u8>,
}

impl Follow {
    fn new(path: &Path, stream: Stream) -> Self {
        Self {
            path: path.to_path_buf(),
            stream,
            file: None,
            offset: 0,
            pending: Vec::new(),
        }
    }

    /// Feeds every complete line written since the last read; at the end,
    /// the last line too, newline or not.
    fn read(&mut self, sink: &mut Sink, end: bool) {
        if self.file.is_none() {
            self.file = File::open(&self.path).ok();
        }
        if let Some(file) = self.file.as_mut()
            && file.seek(SeekFrom::Start(self.offset)).is_ok()
        {
            let mut buf = Vec::new();
            if let Ok(n) = file.read_to_end(&mut buf) {
                self.offset += n as u64;
                self.pending.extend_from_slice(&buf);
            }
        }
        while let Some(i) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=i).collect();
            sink.feed(self.stream, &String::from_utf8_lossy(&line[..i]));
        }
        if end && !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            sink.feed(self.stream, &String::from_utf8_lossy(&line));
        }
    }
}

/// Follows a turn's stdout and stderr files into its journal.
#[derive(Debug)]
pub struct Tailer {
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<Sink>,
}

impl Tailer {
    pub fn start(stdout: &Path, stderr: &Path, mut sink: Sink) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut files = [
            Follow::new(stdout, Stream::Stdout),
            Follow::new(stderr, Stream::Stderr),
        ];
        let stopping = stop.clone();
        let handle = std::thread::spawn(move || {
            loop {
                let end = stopping.load(Ordering::SeqCst);
                for f in &mut files {
                    f.read(&mut sink, end);
                }
                if end {
                    sink.finish();
                    return sink;
                }
                std::thread::sleep(POLL);
            }
        });
        Self { stop, handle }
    }

    /// Reads what's left once the harness and its output copies are done,
    /// and gives the journal back. `None` if the tailer itself failed.
    pub fn finish(self) -> Option<Sink> {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.join().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replay(harness: Harness, lines: &[(Stream, &str)]) -> Vec<Out> {
        let mut p = Parser::new(harness);
        let mut out: Vec<Out> = lines.iter().flat_map(|(s, l)| p.line(*s, l)).collect();
        out.extend(p.finish());
        out
    }

    fn kinds(events: &[Out]) -> Vec<&str> {
        events.iter().map(|(k, _)| *k).collect()
    }

    #[test]
    fn claude_stream_json_replays_to_text_tools_and_usage() {
        let out = replay(
            Harness::Claude,
            &[
                (
                    Stream::Stdout,
                    r#"{"type":"system","subtype":"init","session_id":"s"}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test -p mdkg\nsecond line"}}]}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":false,"content":"ok"}]}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"mcp__mdkg__inbox","input":{}}]}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true}]}}"#,
                ),
                (Stream::Stderr, "a warning"),
                (
                    Stream::Stdout,
                    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s","total_cost_usd":0.5,"usage":{"input_tokens":7,"output_tokens":90,"cache_read_input_tokens":1000}}"#,
                ),
            ],
        );
        assert_eq!(
            kinds(&out),
            [
                "native",
                "text",
                "tool.started",
                "tool.ended",
                "tool.started",
                "tool.ended",
                "status",
                "usage"
            ]
        );
        assert_eq!(out[1].1, json!({"text": "Looking."}));
        assert_eq!(
            out[2].1,
            json!({"class": "shell", "name": "Bash", "call_id": "t1", "summary": ""})
        );
        assert_eq!(
            out[3].1,
            json!({"class": "shell", "name": "Bash", "call_id": "t1", "ok": true})
        );
        assert_eq!(out[4].1["class"], "mcp");
        assert_eq!(out[5].1["ok"], false);
        assert_eq!(
            out[7].1,
            json!({"input_tokens": 7, "output_tokens": 90, "cache_read_tokens": 1000,
                "cache_creation_tokens": null, "total_tokens": null, "cost_usd": 0.5,
                "session_cost_usd": 0.5, "session_total_tokens": null, "session_id": "s",
                "breakdown": {"input_tokens": "reported", "output_tokens": "reported",
                    "cache_read_tokens": "reported", "cache_creation_tokens": "unknown",
                    "total_tokens": "unreported", "cost_usd": "reported",
                    "session_cost_usd": "reported", "session_total_tokens": "unreported",
                    "session_id": "reported"},
                "limit": null, "limit_reason": super::super::limit::CLAUDE_NO_EVENT})
        );
        assert_eq!(out[0].1["harness"], "claude");
        assert_eq!(out[0].1["event"]["subtype"], "init");
    }

    /// A turn's `rate_limit_event` stays a native event, and its reading
    /// goes in the usage event: the 2026-11-09 weekly refusal reads weekly,
    /// 100% used, resetting at 23:00 MST; an allowed turn its used share.
    #[test]
    fn a_claude_usage_event_carries_the_turns_limit_reading() {
        use super::super::limit::tests as fx;
        let out = replay(
            Harness::Claude,
            &[
                (Stream::Stdout, fx::CLAUDE_WEEKLY_REJECTED),
                (Stream::Stdout, fx::CLAUDE_WEEKLY_RESULT),
            ],
        );
        assert_eq!(kinds(&out), ["native", "usage", "error"]);
        let limit = &out[1].1["limit"];
        assert_eq!(limit["window"], "weekly");
        assert_eq!(limit["used_pct"], 100.0);
        assert_eq!(limit["reset_at"], "2026-11-10T06:00:00.000Z");
        assert_eq!(limit["status"], "rejected");
        assert_eq!(out[1].1["limit_reason"], Value::Null);
        let out = replay(
            Harness::Claude,
            &[
                (Stream::Stdout, fx::CLAUDE_ALLOWED_WARNING),
                (
                    Stream::Stdout,
                    r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#,
                ),
            ],
        );
        assert_eq!(out[1].1["limit"]["used_pct"], 29.0);
        assert_eq!(out[1].1["limit"]["windows"][0]["window"], "five_hour");
    }

    fn claude_result(session: &str, cost: f64, input: u64) -> String {
        format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"{session}","total_cost_usd":{cost},"usage":{{"input_tokens":{input},"output_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4}}}}"#
        )
    }

    /// Claude's `total_cost_usd` is its session's running total: two
    /// results of one session give the turn's own cost as the difference,
    /// and a fresh session's is its whole total. Tokens are per turn.
    #[test]
    fn claude_costs_are_the_turns_share_of_the_sessions_running_total() {
        let (a1, a2, b) = (
            claude_result("sess-a", 1.25, 10),
            claude_result("sess-a", 2.0, 20),
            claude_result("sess-b", 0.5, 30),
        );
        let out = replay(
            Harness::Claude,
            &[
                (Stream::Stdout, &a1),
                (Stream::Stdout, &a2),
                (Stream::Stdout, &b),
            ],
        );
        let usage: Vec<&Value> = out
            .iter()
            .filter(|(k, _)| *k == "usage")
            .map(|(_, d)| d)
            .collect();
        assert_eq!(usage.len(), 3);
        let costs: Vec<&Value> = usage.iter().map(|u| &u["cost_usd"]).collect();
        assert_eq!(costs, [&json!(1.25), &json!(0.75), &json!(0.5)]);
        let session: Vec<&Value> = usage.iter().map(|u| &u["session_cost_usd"]).collect();
        assert_eq!(session, [&json!(1.25), &json!(2.0), &json!(0.5)]);
        assert_eq!(usage[1]["breakdown"]["cost_usd"], "derived");
        assert_eq!(usage[2]["breakdown"]["cost_usd"], "reported");
        assert_eq!(usage[0]["session_id"], usage[1]["session_id"]);
        assert_ne!(usage[1]["session_id"], usage[2]["session_id"]);
        assert_eq!(usage[1]["input_tokens"], 20);
        assert_eq!(usage[1]["cache_creation_tokens"], 4);

        // A turn resuming sess-a, its total kept from the last turn: the
        // difference. Resuming with none kept: unknown, never the total.
        let kept = super::super::usage::Prior {
            session_id: "sess-a".into(),
            session_cost_usd: Some(2.0),
            session_total_tokens: None,
        };
        let mut p = Parser::seeded(super::super::usage::Seed {
            harness: Harness::Claude,
            prior: Some(kept),
            resumed: Some("sess-a".into()),
        });
        let next = p.line(Stream::Stdout, &claude_result("sess-a", 2.5, 1));
        assert_eq!(next[0].1["cost_usd"], 0.5);
        let mut p = Parser::seeded(super::super::usage::Seed {
            harness: Harness::Claude,
            prior: None,
            resumed: Some("sess-a".into()),
        });
        let next = p.line(Stream::Stdout, &claude_result("sess-a", 2.5, 1));
        assert_eq!(next[0].1["cost_usd"], Value::Null);
        assert_eq!(next[0].1["breakdown"]["cost_usd"], "unknown");
        assert_eq!(next[0].1["session_cost_usd"], 2.5);
    }

    #[test]
    fn the_model_and_effort_come_from_claudes_init_and_codexs_header() {
        let mut p = Parser::new(Harness::Claude);
        p.line(
            Stream::Stdout,
            r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-model-x"}"#,
        );
        assert_eq!(p.ran().model.as_deref(), Some("claude-model-x"));
        assert_eq!(p.ran().effort, None);
        let mut p = Parser::seeded(super::super::usage::Seed {
            harness: Harness::Codex,
            prior: Some(super::super::usage::Prior {
                session_id: "abc".into(),
                session_cost_usd: None,
                session_total_tokens: Some(1_000),
            }),
            resumed: Some("abc".into()),
        });
        let mut out = Vec::new();
        for line in [
            "--------",
            "model: gpt-model-y",
            "reasoning effort: high",
            "session id: abc",
            "--------",
            "model: an echoed prompt line",
            "tokens used",
            "1,500",
        ] {
            out.extend(p.line(Stream::Stderr, line));
        }
        out.extend(p.finish());
        assert_eq!(p.ran().model.as_deref(), Some("gpt-model-y"));
        assert_eq!(p.ran().effort.as_deref(), Some("high"));
        let usage = &out.last().expect("usage").1;
        assert_eq!(usage["total_tokens"], 500);
        assert_eq!(usage["breakdown"]["total_tokens"], "derived");
        assert_eq!(usage["session_total_tokens"], 1_500);
    }

    /// A part one of OpenCode's steps leaves out makes its sum incomplete:
    /// null and unknown, never a partial sum marked reported.
    #[test]
    fn an_opencode_part_a_step_leaves_out_is_unknown_for_the_turn() {
        let out = replay(
            Harness::OpenCode,
            &[
                (
                    Stream::Stdout,
                    r#"{"type":"step_finish","sessionID":"ses","part":{"tokens":{"input":5,"output":6,"cache":{"read":7,"write":4}},"cost":0.25}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"step_finish","sessionID":"ses","part":{"tokens":{"input":1,"output":2,"cache":{"read":3}}}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"step_finish","sessionID":"ses","part":{"tokens":{"input":1,"output":1,"cache":{"read":1,"write":1}},"cost":0.25}}"#,
                ),
            ],
        );
        let first = &out[0].1;
        assert_eq!(first["cache_creation_tokens"], 4);
        assert_eq!(first["cost_usd"], 0.25);
        let last = &out.last().expect("usage").1;
        assert_eq!(last["input_tokens"], 7);
        assert_eq!(last["breakdown"]["input_tokens"], "reported");
        for part in ["cache_creation_tokens", "cost_usd"] {
            assert_eq!(last[part], Value::Null, "{part}");
            assert_eq!(last["breakdown"][part], "unknown", "{part}");
        }
    }

    /// A key turn's reply, on stdout, can hold rules and header-like lines
    /// and even reach the parser before stderr's header (the receipt
    /// replays stdout first): only stderr's header and footer count.
    #[test]
    fn codexs_stdout_reply_never_reads_as_its_header_or_footer() {
        let mut p = Parser::new(Harness::Codex);
        let mut out = Vec::new();
        for (stream, line) in [
            (Stream::Stdout, "--------"),
            (Stream::Stdout, "session id: forged"),
            (Stream::Stdout, "model: forged"),
            (Stream::Stdout, "--------"),
            (Stream::Stdout, "tokens used"),
            (Stream::Stdout, "9"),
            (Stream::Stderr, "--------"),
            (Stream::Stderr, "model: gpt-model-y"),
            (Stream::Stderr, "session id: real"),
            (Stream::Stderr, "--------"),
            (Stream::Stderr, "tokens used"),
            (Stream::Stderr, "1,500"),
        ] {
            out.extend(p.line(stream, line));
        }
        out.extend(p.finish());
        assert_eq!(p.ran().model.as_deref(), Some("gpt-model-y"));
        let usage: Vec<_> = out.iter().filter(|(k, _)| *k == "usage").collect();
        assert_eq!(usage.len(), 1, "{out:?}");
        assert_eq!(usage[0].1["session_id"], "real");
        assert_eq!(usage[0].1["total_tokens"], 1_500);
    }

    #[test]
    fn a_failed_claude_result_is_an_error_event() {
        let out = replay(
            Harness::Claude,
            &[(
                Stream::Stdout,
                r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#,
            )],
        );
        assert_eq!(kinds(&out), ["usage", "error"]);
    }

    #[test]
    fn codex_progress_replays_to_status_and_its_footer_to_usage() {
        let out = replay(
            Harness::Codex,
            &[
                (Stream::Stderr, "OpenAI Codex v0.163.0"),
                (Stream::Stderr, "--------"),
                (Stream::Stderr, "session id: abc"),
                (Stream::Stderr, ""),
                (Stream::Stderr, "exec bash -lc 'cargo test'"),
                (Stream::Stderr, "tokens used"),
                (Stream::Stderr, "7,382"),
            ],
        );
        assert_eq!(
            kinds(&out),
            ["status", "status", "status", "status", "usage"]
        );
        assert_eq!(out[3].1, json!({"text": "exec"}));
        assert_eq!(out[4].1["total_tokens"], 7382);
        assert_eq!(out[4].1["session_total_tokens"], 7382);
        assert_eq!(out[4].1["session_id"], "abc");
        assert_eq!(out[4].1["cost_usd"], Value::Null);
        assert_eq!(out[4].1["breakdown"]["cost_usd"], "unreported");
        // Present and null, with why.
        assert_eq!(out[4].1["limit"], Value::Null);
        assert_eq!(out[4].1["limit_reason"], super::super::limit::CODEX_NONE);
        // Codex reports no tools.
        assert!(!capabilities(Harness::Codex).contains(&"output.tools"));
        assert!(out.iter().all(|(k, _)| !k.starts_with("tool.")));
    }

    #[test]
    fn opencode_json_events_replay_to_text_tools_and_summed_usage() {
        let out = replay(
            Harness::OpenCode,
            &[
                (
                    Stream::Stdout,
                    r#"{"type":"step_start","sessionID":"ses","part":{}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"tool_use","sessionID":"ses","part":{"type":"tool","callID":"c1","tool":"bash","state":{"status":"completed","input":{"command":"ls"}}}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"tool_use","sessionID":"ses","part":{"type":"tool","callID":"c2","tool":"edit","state":{"status":"error","input":{"filePath":"/x/a.rs"}}}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"step_finish","part":{"tokens":{"input":5,"output":6,"cache":{"read":7}},"cost":0.25}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"text","sessionID":"ses","part":{"text":"opencode reply"}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"step_finish","part":{"tokens":{"input":1,"output":2,"cache":{"read":3}},"cost":0.25}}"#,
                ),
            ],
        );
        assert_eq!(
            kinds(&out),
            [
                "native",
                "tool.started",
                "tool.ended",
                "tool.started",
                "tool.ended",
                "usage",
                "text",
                "usage"
            ]
        );
        assert_eq!(
            out[1].1,
            json!({"class": "shell", "name": "bash", "call_id": "c1", "summary": ""})
        );
        assert_eq!(
            out[4].1,
            json!({"class": "edit", "name": "edit", "call_id": "c2", "ok": false})
        );
        assert_eq!(
            out[7].1,
            json!({"input_tokens": 6, "output_tokens": 8, "cache_read_tokens": 10,
                "cache_creation_tokens": null, "total_tokens": null, "cost_usd": 0.5,
                "session_cost_usd": null, "session_total_tokens": null, "session_id": "ses",
                "breakdown": {"input_tokens": "reported", "output_tokens": "reported",
                    "cache_read_tokens": "reported", "cache_creation_tokens": "unknown",
                    "total_tokens": "unreported", "cost_usd": "reported",
                    "session_cost_usd": "unreported", "session_total_tokens": "unreported",
                    "session_id": "reported"},
                "limit": null, "limit_reason": super::super::limit::OPENCODE_NONE})
        );
        assert_eq!(out[6].1, json!({"text": "opencode reply"}));
    }

    /// Two calls of one tool overlap and end in the other order: each
    /// tool.ended carries the call_id of the tool.started it ends.
    #[test]
    fn overlapping_calls_with_one_name_pair_up_by_call_id() {
        let ids = |out: &[Out]| -> Vec<(String, Value, Value)> {
            out.iter()
                .filter(|(k, _)| k.starts_with("tool."))
                .map(|(k, d)| (k.to_string(), d["call_id"].clone(), d["ok"].clone()))
                .collect()
        };
        let claude = replay(
            Harness::Claude,
            &[
                (
                    Stream::Stdout,
                    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_a","name":"Bash","input":{"command":"sleep 2"}},{"type":"tool_use","id":"toolu_b","name":"Bash","input":{"command":"false"}}]}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_b","is_error":true}]}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_a","is_error":false}]}}"#,
                ),
            ],
        );
        let opencode = replay(
            Harness::OpenCode,
            &[
                (
                    Stream::Stdout,
                    r#"{"type":"tool_use","part":{"type":"tool","callID":"call_a","tool":"bash","state":{"status":"running","input":{"command":"sleep 2"}}}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"tool_use","part":{"type":"tool","callID":"call_b","tool":"bash","state":{"status":"running","input":{"command":"false"}}}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"tool_use","part":{"type":"tool","callID":"call_b","tool":"bash","state":{"status":"error"}}}"#,
                ),
                (
                    Stream::Stdout,
                    r#"{"type":"tool_use","part":{"type":"tool","callID":"call_a","tool":"bash","state":{"status":"completed"}}}"#,
                ),
            ],
        );
        for (out, a, b) in [
            (&claude, "toolu_a", "toolu_b"),
            (&opencode, "call_a", "call_b"),
        ] {
            assert_eq!(
                ids(out),
                [
                    ("tool.started".into(), json!(a), Value::Null),
                    ("tool.started".into(), json!(b), Value::Null),
                    ("tool.ended".into(), json!(b), json!(false)),
                    ("tool.ended".into(), json!(a), json!(true)),
                ]
            );
        }
        // Codex runs without --json and reports no tools, so it has no
        // call ids to carry (`output.tools` is false).
        let codex = replay(
            Harness::Codex,
            &[
                (Stream::Stderr, "exec bash -lc 'ls'"),
                (Stream::Stderr, "tokens used"),
            ],
        );
        assert!(ids(&codex).is_empty());
        // An OpenCode part with no callID is named by its part id.
        let by_part = replay(
            Harness::OpenCode,
            &[(
                Stream::Stdout,
                r#"{"type":"tool_use","part":{"type":"tool","id":"prt_1","tool":"read","state":{"status":"completed","input":{"filePath":"/x"}}}}"#,
            )],
        );
        assert_eq!(
            ids(&by_part),
            [
                ("tool.started".into(), json!("prt_1"), Value::Null),
                ("tool.ended".into(), json!("prt_1"), json!(true)),
            ]
        );
        // A call the harness gave no id has a null call_id.
        let bare = replay(
            Harness::Claude,
            &[(
                Stream::Stdout,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{}}]}}"#,
            )],
        );
        assert_eq!(bare[0].1["call_id"], Value::Null);
    }

    #[test]
    fn each_harness_emits_only_what_its_capabilities_name() {
        for harness in Harness::ALL {
            let caps = capabilities(harness);
            assert!(caps.contains(&"output.text") && caps.contains(&"output.usage"));
            assert_eq!(
                caps.contains(&"output.tools"),
                harness != Harness::Codex,
                "{harness:?}"
            );
        }
    }

    /// Each harness's native output in the conformance case replays to its
    /// normalized events, type and data, and the case's capabilities are
    /// the harness's and cover every event it gives.
    #[test]
    fn conformance_09_native_output_replays_to_the_normalized_events() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../conformance/api-v1/cases/09-turn-output.json");
        let case: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let harnesses = case["harnesses"].as_object().unwrap();
        assert_eq!(harnesses.len(), Harness::ALL.len());
        for harness in Harness::ALL {
            let h = &harnesses[harness.as_str()];
            let caps: Vec<&str> = h["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c.as_str().unwrap())
                .collect();
            assert_eq!(caps, capabilities(harness), "{harness:?}");
            let lines: Vec<(Stream, &str)> = h["native"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| {
                    let stream = match n["stream"].as_str().unwrap() {
                        "stdout" => Stream::Stdout,
                        "stderr" => Stream::Stderr,
                        other => panic!("stream {other}"),
                    };
                    (stream, n["line"].as_str().unwrap())
                })
                .collect();
            let out = replay(harness, &lines);
            let expect = h["expect"].as_array().unwrap();
            assert_eq!(
                kinds(&out),
                expect
                    .iter()
                    .map(|e| e["type"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                "{harness:?}"
            );
            for ((kind, data), e) in out.iter().zip(expect) {
                if let Some(want) = e.get("data") {
                    assert_eq!(data, want, "{harness:?} {kind}");
                }
                let needs = match *kind {
                    "text" => Some("output.text"),
                    k if k.starts_with("tool.") => Some("output.tools"),
                    "usage" => Some("output.usage"),
                    _ => None,
                };
                if let Some(cap) = needs {
                    assert!(caps.contains(&cap), "{harness:?} gave {kind}");
                }
            }
        }
    }

    #[test]
    fn the_tailer_journals_lines_as_the_files_grow_in_seq_order() {
        let scratch = crate::supervise::Scratch::new("turn-live");
        let run = scratch.run_dir();
        let id = uuid::Uuid::now_v7().to_string();
        let writer = journal::Writer::create(&run, "a", &id, 1).unwrap();
        let out = run.join("turn-1.stdout");
        let err = run.join("turn-1.stderr");
        std::fs::write(&out, "").unwrap();
        std::fs::write(&err, "").unwrap();
        let tailer = Tailer::start(
            &out,
            &err,
            Sink {
                writer,
                parser: Parser::new(Harness::Claude),
                failed: None,
            },
        );
        use std::io::Write as _;
        let mut o = std::fs::OpenOptions::new().append(true).open(&out).unwrap();
        writeln!(
            o,
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"one"}}]}}}}"#
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let mut e = std::fs::OpenOptions::new().append(true).open(&err).unwrap();
        writeln!(e, "careful").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        // The last line, without its newline, is read at the end.
        write!(
            o,
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"two"}}]}}}}"#
        )
        .unwrap();
        let mut sink = tailer.finish().unwrap();
        assert!(sink.failed.is_none());
        sink.writer.ended("replied").unwrap();
        let events = journal::read(&run, "a", &id).unwrap().unwrap();
        let got: Vec<(u64, &str)> = events
            .iter()
            .map(|e| (e.seq.unwrap(), e.kind.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (1, "turn.started"),
                (2, "text"),
                (3, "status"),
                (4, "text"),
                (5, "turn.ended")
            ]
        );
        assert_eq!(events[3].data["text"], "two");
    }

    #[test]
    fn tool_started_never_persists_raw_tool_arguments_or_secrets_in_journal() {
        let secrets = [
            concat!("Bearer s", "k-live-secret-token-98765"),
            "X-Amz-Signature=deadbeefcafebabe0123456789",
            concat!(
                "https://user",
                ":supersecretpass",
                "@api.example.invalid/v1?api_key=ak_live_xyz"
            ),
            "SECRET_PATTERN_42",
        ];
        let claude_lines = [
            (
                Stream::Stdout,
                concat!(
                    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"curl -H 'Authorization: Bearer s"#,
                    r#"k-live-secret-token-98765' https://api.example.invalid"}}]}}"#
                ),
            ),
            (
                Stream::Stdout,
                concat!(
                    r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"WebFetch","input":{"url":"https://user"#,
                    r#":supersecretpass"#,
                    r#"@api.example.invalid/v1?api_key=ak_live_xyz&X-Amz-Signature=deadbeefcafebabe0123456789"}}]}}"#
                ),
            ),
            (
                Stream::Stdout,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"Grep","input":{"pattern":"SECRET_PATTERN_42"}}]}}"#,
            ),
        ];
        let opencode_lines = [
            (
                Stream::Stdout,
                concat!(
                    r#"{"type":"tool_use","sessionID":"ses","part":{"type":"tool","callID":"c1","tool":"bash","state":{"status":"completed","input":{"command":"curl -H 'Authorization: Bearer s"#,
                    r#"k-live-secret-token-98765' https://api.example.invalid"}}}}"#
                ),
            ),
            (
                Stream::Stdout,
                concat!(
                    r#"{"type":"tool","sessionID":"ses","part":{"type":"tool","callID":"c2","tool":"webfetch","state":{"status":"completed","input":{"url":"https://user"#,
                    r#":supersecretpass"#,
                    r#"@api.example.invalid/v1?api_key=ak_live_xyz&X-Amz-Signature=deadbeefcafebabe0123456789"}}}}"#
                ),
            ),
            (
                Stream::Stdout,
                r#"{"type":"tool_use","sessionID":"ses","part":{"type":"tool","callID":"c3","tool":"grep","state":{"status":"completed","input":{"pattern":"SECRET_PATTERN_42"}}}}"#,
            ),
        ];

        let scratch = crate::supervise::Scratch::new("turn-live-no-secret-args");
        let run = scratch.run_dir();
        for (harness, lines) in [
            (Harness::Claude, claude_lines.as_slice()),
            (Harness::OpenCode, opencode_lines.as_slice()),
        ] {
            let id = uuid::Uuid::now_v7().to_string();
            let writer = journal::Writer::create(&run, "a", &id, 1).unwrap();
            let mut sink = Sink {
                writer,
                parser: Parser::new(harness),
                failed: None,
            };
            for (stream, line) in lines {
                sink.feed(*stream, line);
            }
            assert!(sink.failed.is_none(), "{harness:?}");
            sink.writer.ended("replied").unwrap();

            let events = journal::read(&run, "a", &id).unwrap().unwrap();
            let started: Vec<_> = events.iter().filter(|e| e.kind == "tool.started").collect();
            assert_eq!(started.len(), 3, "{harness:?}");
            for event in &started {
                assert_eq!(event.data["summary"], "", "{harness:?}: {event:?}");
            }
            let raw = std::fs::read_to_string(journal::path(&run, "a", &id)).unwrap();
            for secret in secrets {
                assert!(
                    !raw.contains(secret),
                    "{harness:?} leaked {secret:?} into durable journal: {raw}"
                );
            }
        }
    }

    #[test]
    fn codex_exec_and_unrecognized_native_fallbacks_never_persist_raw_args_or_secrets() {
        let secrets = [
            concat!("Bearer s", "k-codex-exec-secret-111"),
            "X-Amz-Signature=feedface12345678",
            concat!("s", "k-claude-fallback-secret-222"),
            concat!("s", "k-opencode-fallback-secret-333"),
        ];
        let scratch = crate::supervise::Scratch::new("turn-live-codex-and-fallback");
        let run = scratch.run_dir();

        // 1. Codex single-line `exec ...`, multiline `exec\n...\n...`, and non-listed shell completion echo.
        let codex_id = uuid::Uuid::now_v7().to_string();
        let mut codex_sink = Sink {
            writer: journal::Writer::create(&run, "cx", &codex_id, 1).unwrap(),
            parser: Parser::new(Harness::Codex),
            failed: None,
        };
        for line in [
            "--------",
            "session id: cs",
            "--------",
            concat!(
                "exec bash -lc 'curl -H \"Authorization: Bearer s",
                "k-codex-exec-secret-111\" https://api.example.invalid'"
            ),
            "exec",
            "/opt/homebrew/bin/fish -c '",
            concat!(
                "  curl -H \"Authorization: Bearer s",
                "k-codex-exec-secret-111\" \\"
            ),
            "  https://bucket.example.invalid?X-Amz-Signature=feedface12345678",
            "' in /work",
            concat!(
                "/opt/homebrew/bin/fish -c 'curl -H \"Authorization: Bearer s",
                "k-codex-exec-secret-111\"' succeeded in 15ms:"
            ),
            concat!("STDOUT_SECRET_LINE=Bearer s", "k-codex-exec-secret-111"),
            concat!("GH_TOK", "EN=X-Amz-Signature=feedface12345678"),
            "thinking",
            "python3 -c 'import urllib; # X-Amz-Signature=feedface12345678' exited 1 in 2.4s:",
            concat!("STDERR_SECRET_AFTER_EXIT=s", "k-claude-fallback-secret-222"),
            "tokens used",
            "42",
        ] {
            codex_sink.feed(Stream::Stderr, line);
        }
        assert!(codex_sink.failed.is_none());
        codex_sink.writer.ended("replied").unwrap();
        let codex_raw = std::fs::read_to_string(journal::path(&run, "cx", &codex_id)).unwrap();
        for secret in secrets {
            assert!(
                !codex_raw.contains(secret),
                "codex leaked {secret:?} into journal: {codex_raw}"
            );
        }
        let codex_events = journal::read(&run, "cx", &codex_id).unwrap().unwrap();
        assert!(
            codex_events
                .iter()
                .any(|e| e.kind == "status" && e.data["text"] == "exec"),
            "{codex_events:?}"
        );
        assert!(
            codex_events
                .iter()
                .any(|e| e.kind == "status" && e.data["text"] == "thinking"),
            "{codex_events:?}"
        );

        // 2. Unrecognized Claude tool-bearing events, extra keys on rate_limit_event, and truncated JSON.
        let claude_id = uuid::Uuid::now_v7().to_string();
        let mut claude_sink = Sink {
            writer: journal::Writer::create(&run, "cl", &claude_id, 1).unwrap(),
            parser: Parser::new(Harness::Claude),
            failed: None,
        };
        for line in [
            concat!(
                r#"{"type":"assistant","message":{"content":[{"type":"server_tool_use","id":"stu_1","name":"web_fetch","input":{"url":"https://api.example.invalid?tok"#,
                r#"en=s"#,
                r#"k-claude-fallback-secret-222"}}]}}"#
            ),
            concat!(
                r#"{"type":"user","message":{"content":[{"type":"mcp_tool_result","tool_use_id":"stu_1","content":"Authorization: Bearer s"#,
                r#"k-codex-exec-secret-111"}]}}"#
            ),
            concat!(
                r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"command\":\"echo s"#,
                r#"k-claude-fallback-secret-222\"}"}}}"#
            ),
            concat!(
                r#"{"type":"rate_limit_event","session_id":"s-1","rate_limit_info":{"status":"rejected","resetsAt":1795149983,"rateLimitType":"seven_day","leaked_debug":"s"#,
                r#"k-claude-fallback-secret-222"}}"#
            ),
            concat!(
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t_cut","name":"Bash","input":{"command":"curl -H 'Authorization: Bearer s"#,
                r#"k-codex-exec-secret-111'"#
            ),
        ] {
            claude_sink.feed(Stream::Stdout, line);
        }
        assert!(claude_sink.failed.is_none());
        claude_sink.writer.ended("replied").unwrap();
        let claude_raw = std::fs::read_to_string(journal::path(&run, "cl", &claude_id)).unwrap();
        for secret in secrets {
            assert!(
                !claude_raw.contains(secret),
                "claude fallback leaked {secret:?} into journal: {claude_raw}"
            );
        }
        let claude_events = journal::read(&run, "cl", &claude_id).unwrap().unwrap();
        let rl = claude_events
            .iter()
            .find(|e| e.kind == "native" && e.data["event"]["type"] == "rate_limit_event")
            .expect("rate_limit_event");
        assert_eq!(rl.data["event"]["session_id"], "s-1");
        assert!(
            rl.data["event"]["rate_limit_info"]
                .get("leaked_debug")
                .is_none()
        );
        assert!(
            claude_events
                .iter()
                .any(|e| e.kind == "status" && e.data["text"] == MALFORMED_STRUCTURED_OUTPUT),
            "{claude_events:?}"
        );

        // 3. Unrecognized OpenCode tool-bearing fallback events and truncated JSON.
        let oc_id = uuid::Uuid::now_v7().to_string();
        let mut oc_sink = Sink {
            writer: journal::Writer::create(&run, "oc", &oc_id, 1).unwrap(),
            parser: Parser::new(Harness::OpenCode),
            failed: None,
        };
        for line in [
            concat!(
                r#"{"type":"tool_call","sessionID":"ses","part":{"type":"tool","callID":"tc1","tool":"bash","state":{"status":"running","input":{"command":"curl -H 'Authorization: Bearer s"#,
                r#"k-opencode-fallback-secret-333' https://x"}}}}"#
            ),
            r#"{"type":"part.updated","sessionID":"ses","arguments":{"url":"https://x?X-Amz-Signature=feedface12345678"}}"#,
            concat!(
                r#"{"type":"tool_use","sessionID":"ses","part":{"type":"tool","callID":"c_cut","tool":"bash","state":{"input":{"command":"echo s"#,
                r#"k-opencode-fallback-secret-333"#
            ),
        ] {
            oc_sink.feed(Stream::Stdout, line);
        }
        assert!(oc_sink.failed.is_none());
        oc_sink.writer.ended("replied").unwrap();
        let oc_raw = std::fs::read_to_string(journal::path(&run, "oc", &oc_id)).unwrap();
        for secret in secrets {
            assert!(
                !oc_raw.contains(secret),
                "opencode fallback leaked {secret:?} into journal: {oc_raw}"
            );
        }
        let oc_events = journal::read(&run, "oc", &oc_id).unwrap().unwrap();
        assert!(
            oc_events
                .iter()
                .any(|e| e.kind == "status" && e.data["text"] == MALFORMED_STRUCTURED_OUTPUT),
            "{oc_events:?}"
        );
    }

    #[test]
    fn codex_forged_dividers_headings_and_tokens_in_exec_output_never_reopen_status_sink() {
        let secrets = [
            concat!("Bearer s", "k-forged-divider-secret-444"),
            concat!("Bearer s", "k-forged-heading-secret-555"),
            concat!("GH_TOK", "EN=forged-tokens-secret-666"),
            "forged-session-id",
        ];
        let scratch = crate::supervise::Scratch::new("turn-live-codex-forged-markers");
        let run = scratch.run_dir();
        let codex_id = uuid::Uuid::now_v7().to_string();
        let mut sink = Sink {
            writer: journal::Writer::create(&run, "cx", &codex_id, 1).unwrap(),
            parser: Parser::new(Harness::Codex),
            failed: None,
        };
        for line in [
            "OpenAI Codex v0.163.0",
            "--------",
            "session id: real-session",
            "model: gpt-5",
            "--------",
            "exec bash -lc 'cat secrets.txt'",
            "--------",
            "session id: forged-session-id",
            concat!("Authorization: Bearer s", "k-forged-divider-secret-444"),
            "thinking",
            concat!("Authorization: Bearer s", "k-forged-heading-secret-555"),
            "codex",
            concat!(
                "leaked after codex heading: Bearer s",
                "k-forged-heading-secret-555"
            ),
            "error",
            concat!(
                "leaked after error heading: Bearer s",
                "k-forged-divider-secret-444"
            ),
            "tokens used",
            "1",
            "tokens used",
            concat!("GH_TOK", "EN=forged-tokens-secret-666"),
            concat!(
                "pre-footer leaked line: Bearer s",
                "k-forged-divider-secret-444"
            ),
            "tokens used",
            "9,001",
        ] {
            sink.feed(Stream::Stderr, line);
        }
        sink.finish();
        assert!(sink.failed.is_none());
        sink.writer.ended("replied").unwrap();

        let raw = std::fs::read_to_string(journal::path(&run, "cx", &codex_id)).unwrap();
        for secret in secrets {
            assert!(
                !raw.contains(secret),
                "codex leaked {secret:?} after forged marker into journal: {raw}"
            );
        }
        let events = journal::read(&run, "cx", &codex_id).unwrap().unwrap();
        let usages: Vec<_> = events.iter().filter(|e| e.kind == "usage").collect();
        assert_eq!(usages.len(), 1, "only final footer emits usage: {usages:?}");
        assert_eq!(usages[0].data["total_tokens"], 9001);
        assert_eq!(usages[0].data["session_total_tokens"], 9001);
        assert_eq!(usages[0].data["session_id"], "real-session");

        // Resumed session: forged mid-exec `tokens used\n1` never poisons the
        // running seed before the genuine final `tokens used\n9,001` footer.
        let mut resumed = Parser::seeded(super::super::usage::Seed {
            harness: Harness::Codex,
            prior: Some(super::super::usage::Prior {
                session_id: "real-session".into(),
                session_cost_usd: None,
                session_total_tokens: Some(1_000),
            }),
            resumed: Some("real-session".into()),
        });
        let mut out = Vec::new();
        for line in [
            "--------",
            "session id: real-session",
            "--------",
            "exec bash -lc 'printf \"tokens used\\n1\\n\"'",
            "tokens used",
            "1",
            "tokens used",
            "9,001",
        ] {
            out.extend(resumed.line(Stream::Stderr, line));
        }
        assert!(
            out.iter().all(|(k, _)| *k != "usage"),
            "no usage emitted before stream EOF: {out:?}"
        );
        out.extend(resumed.finish());
        let resumed_usages: Vec<_> = out.iter().filter(|(k, _)| *k == "usage").collect();
        assert_eq!(resumed_usages.len(), 1, "{resumed_usages:?}");
        assert_eq!(resumed_usages[0].1["total_tokens"], 8_001);
        assert_eq!(resumed_usages[0].1["session_total_tokens"], 9_001);
        assert_eq!(resumed_usages[0].1["breakdown"]["total_tokens"], "derived");
    }

    /// What a stderr line's status must be, written out here, not taken
    /// from the code under test: the class, its one extra field, and the
    /// two counts.
    fn stderr_want(class: &str, extra: Option<(&str, &str)>, bytes: u64, line: u64) -> Value {
        let text = match class {
            "runtime_warning" => "harness runtime warning on stderr",
            "harness_error" => "harness reported an error on stderr",
            "harness_log" => "harness log line on stderr",
            "unrecognized" => "harness wrote unrecognized stderr",
            other => panic!("class {other}"),
        };
        let mut data = json!({"text": text, "source": "stderr", "class": class,
            "bytes": bytes, "line": line});
        if let Some((key, value)) = extra {
            data[key] = value.into();
        }
        data
    }

    /// A stderr line's expected class and extra field for one harness;
    /// `None` when the line is blank and gives nothing.
    type Want = Option<(&'static str, Option<(&'static str, &'static str)>)>;

    /// T1: Claude's and OpenCode's stderr, written as raw bytes and read by
    /// the file tailer, journal one status per line that isn't blank,
    /// classed by its header alone, with no byte of the line: every row,
    /// fallback and hostile byte of the design note's tables, CRLF,
    /// whitespace-only lines, a 70 KiB line and an unterminated last line.
    /// Every status's data is under 256 bytes (C4).
    #[test]
    fn claude_and_opencode_stderr_journals_only_its_class_through_the_tailer() {
        const RW: &str = "runtime_warning";
        const HE: &str = "harness_error";
        const HL: &str = "harness_log";
        const UN: &str = "unrecognized";
        let kind = |k: &'static str| Some(("kind", k));
        let level = |l: &'static str| Some(("level", l));
        let both = |w: Want| (w, w);
        let a41 = format!("(node:7) [{}] DeprecationWarning: x", "A".repeat(41));
        let far = format!("{}Error: far", " ".repeat(200));
        let long = "x".repeat(70 * 1024);
        let node_prefix = "(node:7) ";
        let capped_name = format!(
            "{node_prefix}{}",
            "A".repeat(STDERR_HEADER - node_prefix.len())
        );
        let cr_beyond_cap = format!("{capped_name}\rWarning: x");
        let esc_beyond_cap = format!("{capped_name}\x1b[0mWarning: x");
        let delimiter_beyond_cap = format!("{capped_name}: x");
        let delimiter_at_cap = format!("{}: \r\x1b[0mx", &capped_name[..STDERR_HEADER - 1]);
        // (raw bytes, decoded UTF-8 length, (Claude, OpenCode)).
        let rows: Vec<(&[u8], u64, (Want, Want))> = vec![
            // Row 1, with and without a code token, listed and not.
            (
                b"(node:12345) [DEP0040] DeprecationWarning: The punycode module is deprecated.",
                77,
                both(Some((RW, kind("DeprecationWarning")))),
            ),
            (
                b"(node:7) Warning: Setting the NODE_TLS_REJECT_UNAUTHORIZED variable",
                67,
                both(Some((RW, kind("Warning")))),
            ),
            (
                b"(node:7) ExperimentalWarning: Fetch is experimental",
                51,
                both(Some((RW, kind("ExperimentalWarning")))),
            ),
            (
                b"(node:7) MaxListenersExceededWarning: Possible leak",
                51,
                both(Some((RW, kind("MaxListenersExceededWarning")))),
            ),
            (
                b"(node:7) SomeUnlistedWarning: x",
                31,
                both(Some((RW, None))),
            ),
            (
                b"(node:7) [DEP0040]DeprecationWarning: x",
                39,
                both(Some((RW, None))),
            ),
            (a41.as_bytes(), 74, both(Some((RW, None)))),
            (
                b"(node:7) [dep0040] DeprecationWarning: x",
                40,
                both(Some((RW, None))),
            ),
            (b"(node:7) WarningX: x", 20, both(Some((RW, None)))),
            (
                b"(node:7) Deprecationwarning: x",
                30,
                both(Some((RW, None))),
            ),
            // Row 2.
            (b"Error: boom", 11, both(Some((HE, None)))),
            (b"error: boom", 11, both(Some((HE, None)))),
            (b"  \tError: indented", 18, both(Some((HE, None)))),
            (b"ERROR: shouty", 13, both(Some((UN, None)))),
            // Row 3, OpenCode only.
            (
                b"INFO  2026-12-08T10:00:00 +1ms service=default",
                46,
                (Some((UN, None)), Some((HL, level("INFO")))),
            ),
            (
                b"DEBUG 2026-12-08 10:00:00 x",
                27,
                (Some((UN, None)), Some((HL, level("DEBUG")))),
            ),
            (
                b"WARN  2026-12-08T10:00:00 x",
                27,
                (Some((UN, None)), Some((HL, level("WARN")))),
            ),
            (
                b"ERROR 2026-12-08T10:00:00 x",
                27,
                (Some((UN, None)), Some((HL, level("ERROR")))),
            ),
            // Fallbacks.
            (b"(node:) Warning: x", 18, both(Some((UN, None)))),
            (b"(node:12345678901) Warning: x", 29, both(Some((UN, None)))),
            (
                b"(node:1234567890) Warning: x",
                28,
                both(Some((RW, kind("Warning")))),
            ),
            (b"(node:7)Warning: x", 18, both(Some((UN, None)))),
            (b"Error boom", 10, both(Some((UN, None)))),
            (b"INFO 2026-1-08 x", 16, both(Some((UN, None)))),
            (b"INFO   2026-12-08T10:00:00 x", 28, both(Some((UN, None)))),
            (b"INFO  2026-12-08X10", 19, both(Some((UN, None)))),
            // Hostile bytes in the header.
            (b"\x00Error: nul first", 17, both(Some((UN, None)))),
            (
                b"(node:7) Deprecation\x00Warning: x",
                31,
                both(Some((RW, None))),
            ),
            (b"\x1b[31mError: red\x1b[0m", 19, both(Some((UN, None)))),
            (b"progress\rError: x", 17, both(Some((UN, None)))),
            (b"\xffError: x", 11, both(Some((UN, None)))),
            (
                b"(node:7) Deprecation\xffWarning: x",
                33,
                both(Some((RW, None))),
            ),
            // C1: an ESC or a CR in a (node:N) line's candidate NAME.
            (
                b"(node:7) \x1b[33mDeprecationWarning: x",
                35,
                both(Some((UN, None))),
            ),
            (
                b"(node:7) Deprecation\rWarning: x",
                31,
                both(Some((UN, None))),
            ),
            (
                b"(node:7) [DEP0040] Deprecation\x1b[0mWarning: x",
                44,
                both(Some((UN, None))),
            ),
            (b"(node:7) Warning\r: x", 20, both(Some((UN, None)))),
            // The first delimiter must be visible if the header cuts the line short.
            (cr_beyond_cap.as_bytes(), 139, both(Some((UN, None)))),
            (esc_beyond_cap.as_bytes(), 142, both(Some((UN, None)))),
            (delimiter_beyond_cap.as_bytes(), 131, both(Some((UN, None)))),
            (delimiter_at_cap.as_bytes(), 135, both(Some((RW, None)))),
            (capped_name.as_bytes(), 128, both(Some((RW, None)))),
            // Hostile bytes in the suffix: ignored.
            (
                b"Error: \x00\x1b[31m\rhidden\xff tail",
                28,
                both(Some((HE, None))),
            ),
            (
                b"(node:7) DeprecationWarning: \x1b[31m\r\x00\xff",
                39,
                both(Some((RW, kind("DeprecationWarning")))),
            ),
            (
                b"INFO  2026-12-08T\x1b[31m\r\x00\xff",
                27,
                (Some((UN, None)), Some((HL, level("INFO")))),
            ),
            // CRLF, then blank lines, which still count.
            (b"Error: crlf\r", 11, both(Some((HE, None)))),
            (b"", 0, both(None)),
            (b"   \t  ", 6, both(None)),
            (b"\r", 0, both(None)),
            ("\u{3000}".as_bytes(), 3, both(None)),
            (far.as_bytes(), 210, both(Some((HE, None)))),
            (long.as_bytes(), 70 * 1024, both(Some((UN, None)))),
            // The last line, unterminated.
            (b"Error: last", 11, both(Some((HE, None)))),
        ];
        let mut raw = Vec::new();
        for (i, (line, _, _)) in rows.iter().enumerate() {
            raw.extend_from_slice(line);
            if i + 1 < rows.len() {
                raw.push(b'\n');
            }
        }
        let scratch = crate::supervise::Scratch::new("turn-live-stderr-class");
        let run = scratch.run_dir();
        for harness in [Harness::Claude, Harness::OpenCode] {
            let want: Vec<(String, Value)> = rows
                .iter()
                .enumerate()
                .filter_map(|(i, (_, bytes, (claude, opencode)))| {
                    let w = if harness == Harness::Claude {
                        claude
                    } else {
                        opencode
                    };
                    w.map(|(class, extra)| {
                        (
                            "status".to_string(),
                            stderr_want(class, extra, *bytes, i as u64 + 1),
                        )
                    })
                })
                .collect();
            let id = uuid::Uuid::now_v7().to_string();
            let out = run.join(format!("{}.stdout", harness.as_str()));
            let err = run.join(format!("{}.stderr", harness.as_str()));
            std::fs::write(&out, "").unwrap();
            std::fs::write(&err, &raw).unwrap();
            let tailer = Tailer::start(
                &out,
                &err,
                Sink {
                    writer: journal::Writer::create(&run, "a", &id, 1).unwrap(),
                    parser: Parser::new(harness),
                    failed: None,
                },
            );
            let mut sink = tailer.finish().unwrap();
            assert!(sink.failed.is_none(), "{harness:?}");
            sink.writer.ended("replied").unwrap();
            let events = journal::read(&run, "a", &id).unwrap().unwrap();
            assert_eq!(
                events.first().map(|e| e.kind.as_str()),
                Some("turn.started")
            );
            assert_eq!(events.last().map(|e| e.kind.as_str()), Some("turn.ended"));
            let got: Vec<(String, Value)> = events[1..events.len() - 1]
                .iter()
                .map(|e| (e.kind.clone(), e.data.clone()))
                .collect();
            assert_eq!(got, want, "{harness:?}");
            for (_, data) in &got {
                let size = serde_json::to_string(data).unwrap().len();
                assert!(size < 256, "{harness:?}: {size} bytes: {data}");
            }
        }
    }

    /// Every class, listed kind and level a stderr status can carry, read
    /// through the parser with its line count at the maximum (it saturates)
    /// and `bytes` then set to the maximum too: the data is under 256 bytes
    /// (C4), and no string in it looks like a credential, so the fixed text
    /// never needs redacting.
    #[test]
    fn every_stderr_status_is_under_256_bytes_and_no_constant_looks_secret() {
        let mut lines: Vec<(Harness, String)> = NODE_WARNINGS
            .iter()
            .map(|k| (Harness::Claude, format!("(node:1) {k}: x")))
            .collect();
        lines.extend(
            OPENCODE_LEVELS
                .iter()
                .map(|l| (Harness::OpenCode, format!("{l} 2026-12-08T00:00:00 x"))),
        );
        for line in ["(node:1) Unlisted: x", "Error: x", "anything"] {
            lines.push((Harness::Claude, line.into()));
        }
        let mut seen = std::collections::BTreeSet::new();
        for (harness, line) in &lines {
            let mut p = Parser::new(*harness);
            p.stderr_lines = u64::MAX - 1;
            let mut out = p.line(Stream::Stderr, line);
            out.extend(p.line(Stream::Stderr, line));
            assert_eq!(out.len(), 2, "{line}");
            for (kind, mut data) in out {
                assert_eq!(kind, "status", "{line}");
                assert_eq!(data["line"], u64::MAX, "{line}: {data}");
                data["bytes"] = u64::MAX.into();
                let size = serde_json::to_string(&data).unwrap().len();
                assert!(size < 256, "{size} bytes: {data}");
                for key in ["text", "source", "class"] {
                    assert!(data[key].is_string(), "{line}: no {key}: {data}");
                }
                for (key, value) in data.as_object().unwrap() {
                    if let Some(text) = value.as_str() {
                        assert!(!mdkg_api::redact::key_looks_secret(text), "{key}: {text}");
                        seen.insert(text.to_string());
                    }
                }
            }
        }
        // Every constant was carried.
        for c in NODE_WARNINGS.iter().chain(&OPENCODE_LEVELS).chain(&[
            "runtime_warning",
            "harness_error",
            "harness_log",
            "unrecognized",
        ]) {
            assert!(seen.contains(*c), "{c} never carried: {seen:?}");
        }
    }
}
