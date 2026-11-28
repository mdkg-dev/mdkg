//! Why a turn failed, as a class a supervisor can act on: its retry backs
//! off on a transient cause, waits for a usage cap's reset, and never
//! retries a missing login or an explicit stop.
//!
//! The class is read from what the launcher itself saw (its own timeout,
//! its own stop, the harness's exit signal, the limit and capacity checks
//! the turn already makes) and from the harness's own final error, by a
//! table per harness. Only the harness's own error is read ([`error_texts`]:
//! the values of its error event, and its final error line), never
//! transcript text that could quote mail or code, nor a field's name, and
//! the class is a word, never a message.

use serde::{Deserialize, Serialize};

use crate::Harness;

/// A failed turn's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// The login's usage cap (or quota) was reached: it waits for the reset.
    Cap,
    /// The prompt or session was past the model's context limit.
    Context,
    /// The harness ran out of memory, or the system's memory killer ended
    /// it (an unexplained SIGKILL).
    Oom,
    /// The provider couldn't be reached: a dropped connection, DNS, TLS.
    Network,
    /// The provider answered with a server error, overload, capacity or
    /// throttling (5xx, 529, 429 with no cap named).
    #[serde(rename = "provider_5xx")]
    Provider5xx,
    /// The turn ran past its time limit, or a request timed out.
    Timeout,
    /// A tool call the provider or harness refused.
    Tool,
    /// The harness isn't signed in, or its credentials were refused.
    Auth,
    /// The turn was stopped on purpose: a stop or a signal to mdkg.
    Stopped,
    /// None of the above.
    Unknown,
}

impl Cause {
    pub fn as_str(self) -> &'static str {
        match self {
            Cause::Cap => "cap",
            Cause::Context => "context",
            Cause::Oom => "oom",
            Cause::Network => "network",
            Cause::Provider5xx => "provider_5xx",
            Cause::Timeout => "timeout",
            Cause::Tool => "tool",
            Cause::Auth => "auth",
            Cause::Stopped => "stopped",
            Cause::Unknown => "unknown",
        }
    }

    /// Whether a retry backs off and runs the turn again: a cause outside
    /// the turn and likely to pass (network, provider, timeout).
    pub fn transient(self) -> bool {
        matches!(self, Cause::Network | Cause::Provider5xx | Cause::Timeout)
    }

    /// The class an error's code gives on its own, for an error that
    /// carries none: a missing login, a reached limit, else unknown.
    pub fn of_code(code: &str) -> Self {
        match code {
            crate::error::CODE_LOGIN_REQUIRED => Cause::Auth,
            crate::error::CODE_LIMIT_REACHED => Cause::Cap,
            crate::error::CODE_STOPPED => Cause::Stopped,
            _ => Cause::Unknown,
        }
    }
}

/// A failed turn's class: the one its failure recorded, else the one
/// its code gives.
pub fn of(e: &crate::RunError) -> Cause {
    e.cause.unwrap_or_else(|| Cause::of_code(&e.code))
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the launcher saw of a failed turn.
#[derive(Debug, Clone, Default)]
pub struct Seen<'a> {
    /// The error's code.
    pub code: &'a str,
    /// mdkg was stopping (a signal to it, or a stop) when the turn ended.
    pub stopping: bool,
    /// The launcher stopped the harness at the turn's time limit.
    pub timed_out: bool,
    /// The signal that ended the harness, when one did.
    pub signal: Option<i32>,
    /// The turn's check found the login's usage limit.
    pub limited: bool,
    /// The turn's check found the model at capacity, or the provider
    /// throttling (429 with no limit named).
    pub busy: bool,
    /// The harness's own error, as [`error_texts`] reads it.
    pub lines: &'a [String],
}

/// The class of a failed turn of harness `h`.
pub fn classify(h: Harness, seen: &Seen<'_>) -> Cause {
    use rustix::process::Signal;
    let by_signal = |s: Signal| seen.signal == Some(s.as_raw());
    if seen.stopping || by_signal(Signal::TERM) || by_signal(Signal::INT) || by_signal(Signal::HUP)
    {
        return Cause::Stopped;
    }
    if seen.timed_out {
        return Cause::Timeout;
    }
    let by_code = Cause::of_code(seen.code);
    if by_code != Cause::Unknown {
        return by_code;
    }
    if seen.limited {
        return Cause::Cap;
    }
    let text: Vec<String> = seen.lines.iter().map(|l| l.to_ascii_lowercase()).collect();
    // The order is the table's: a line naming two causes takes the first
    // (an auth refusal reported as a 401 is auth, not a provider error).
    for (cause, test) in table(h) {
        if text.iter().any(|l| test(l)) {
            return *cause;
        }
    }
    if seen.busy {
        return Cause::Provider5xx;
    }
    // Nothing of mdkg's sent it, and the harness said nothing: the
    // system's memory killer is what sends SIGKILL unasked.
    if by_signal(Signal::KILL) {
        return Cause::Oom;
    }
    Cause::Unknown
}

/// The harness's own error as text a table reads. For a harness in a
/// structured protocol (`structured`, as its adapter in mdkg-run declares
/// it), the values of its error event: Claude's final
/// `result` when it's an error, OpenCode's last `error` event wherever it
/// falls (it may print more events after one). Only values count, never a
/// field's name (Claude's results carry `api_error_status` whatever went
/// wrong), and a status number reads as `status <n>`. No other event
/// counts: a transcript event may quote anything. Then `final_line`, the
/// last line of its stderr (or of its stdout when stderr is empty), when it
/// isn't a JSON event. A harness whose output is text (Codex) prints its
/// transcript there too, so its final line counts only when it `exited` on
/// its own with an exit status, as the capacity check reads it: killed,
/// timed out or cut off, its last line is wherever its transcript stopped.
pub fn error_texts(
    h: Harness,
    structured: bool,
    stdout: &str,
    final_line: Option<&str>,
    exited: bool,
) -> Vec<String> {
    let mut texts = Vec::new();
    if let Some(event) = error_event(h, structured, stdout) {
        let fields: &[&str] = match h {
            Harness::Claude => &["result", "subtype", "api_error_status", "error"],
            _ => &["error"],
        };
        for field in fields {
            if let Some(v) = event.get(field) {
                values(field, v, &mut texts);
            }
        }
    }
    if let Some(line) = final_line
        .filter(|_| structured || exited)
        .filter(|l| !l.trim_start().starts_with('{'))
    {
        texts.push(line.to_string());
    }
    texts
}

/// Harness `h`'s error event in its `stdout`, if it's in a structured
/// protocol and ended on one.
fn error_event(h: Harness, structured: bool, stdout: &str) -> Option<serde_json::Value> {
    if !structured {
        return None;
    }
    let (kind, hint) = match h {
        Harness::Claude => ("result", "\"result\""),
        Harness::OpenCode => ("error", "\"error\""),
        Harness::Codex => return None,
    };
    let event = stdout
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| l.starts_with('{') && l.contains(hint))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("type").and_then(|t| t.as_str()) == Some(kind))?;
    match h {
        Harness::Claude => {
            (event.get("is_error") == Some(&serde_json::Value::Bool(true))).then_some(event)
        }
        _ => Some(event),
    }
}

/// The text values in `v` (under the field `key`): strings as they are, a
/// number under a status field as `status <n>`, nothing of the field names.
fn values(key: &str, v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Number(n) if key.to_ascii_lowercase().contains("status") => {
            out.push(format!("status {n}"));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|i| values(key, i, out)),
        serde_json::Value::Object(map) => map.iter().for_each(|(k, v)| values(k, v, out)),
        _ => {}
    }
}

type Test = fn(&str) -> bool;

/// The harness's error table, in order: the first cause whose test a line
/// passes is the class.
fn table(h: Harness) -> &'static [(Cause, Test)] {
    match h {
        Harness::Claude => &[
            (Cause::Auth, |l| auth(l) || has(l, CLAUDE_AUTH)),
            (Cause::Cap, |l| cap(l) || has(l, CLAUDE_CAP)),
            (Cause::Context, |l| context(l) || has(l, CLAUDE_CONTEXT)),
            (Cause::Oom, oom),
            (Cause::Tool, |l| tool(l) || has(l, CLAUDE_TOOL)),
            (Cause::Provider5xx, |l| {
                provider(l) || has(l, CLAUDE_PROVIDER)
            }),
            (Cause::Timeout, |l| timeout(l) || has(l, CLAUDE_TIMEOUT)),
            (Cause::Network, |l| network(l) || has(l, CLAUDE_NETWORK)),
        ],
        Harness::Codex => &[
            (Cause::Auth, |l| auth(l) || has(l, CODEX_AUTH)),
            (Cause::Cap, |l| cap(l) || has(l, CODEX_CAP)),
            (Cause::Context, |l| context(l) || has(l, CODEX_CONTEXT)),
            (Cause::Oom, oom),
            (Cause::Tool, tool),
            (Cause::Provider5xx, provider),
            (Cause::Timeout, timeout),
            (Cause::Network, |l| network(l) || has(l, CODEX_NETWORK)),
        ],
        Harness::OpenCode => &[
            (Cause::Auth, |l| auth(l) || has(l, OPENCODE_AUTH)),
            (Cause::Cap, cap),
            (Cause::Context, |l| context(l) || has(l, OPENCODE_CONTEXT)),
            (Cause::Oom, oom),
            (Cause::Tool, |l| tool(l) || has(l, OPENCODE_TOOL)),
            (Cause::Provider5xx, provider),
            (Cause::Timeout, timeout),
            (Cause::Network, network),
        ],
    }
}

fn has(line: &str, words: &[&str]) -> bool {
    words.iter().any(|w| line.contains(w))
}

/// Whether `line` names an HTTP status in `range` after one of the ways
/// harnesses print one (`API Error: 529`, `unexpected status 502`,
/// `"statusCode":500`, `HTTP 503`).
fn status_in(line: &str, range: std::ops::RangeInclusive<u16>) -> bool {
    const BEFORE: [&str; 7] = [
        "api error: ",
        "status ",
        "status: ",
        "status code ",
        "\"statuscode\":",
        "\"status\":",
        "http ",
    ];
    BEFORE.iter().any(|before| {
        line.match_indices(before).any(|(at, _)| {
            let rest = line[at + before.len()..].trim_start();
            rest.get(..3)
                .filter(|d| d.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|d| d.parse::<u16>().ok())
                .is_some_and(|code| {
                    range.contains(&code) && !rest.as_bytes().get(3).is_some_and(u8::is_ascii_digit)
                })
        })
    })
}

fn auth(l: &str) -> bool {
    status_in(l, 401..=401)
        || status_in(l, 403..=403)
        || has(
            l,
            &[
                "not logged in",
                "login required",
                "invalid api key",
                "invalid x-api-key",
                "authentication_error",
                "authentication failed",
                "unauthorized",
                "token has expired",
                "token expired",
                "invalid_grant",
            ],
        )
}

fn cap(l: &str) -> bool {
    has(
        l,
        &[
            "usage limit",
            "insufficient_quota",
            "quota exceeded",
            "exceeded your current quota",
            "credit balance is too low",
        ],
    )
}

fn context(l: &str) -> bool {
    has(
        l,
        &[
            "context window",
            "context length",
            "context_length_exceeded",
            "maximum context",
            "too many tokens",
            "input is too long",
        ],
    )
}

fn oom(l: &str) -> bool {
    has(
        l,
        &[
            "out of memory",
            "cannot allocate memory",
            "memory allocation failed",
            "allocation failed",
        ],
    )
}

fn tool(l: &str) -> bool {
    has(
        l,
        &[
            "tool_use",
            "tool_result",
            "input_schema",
            "invalid tool",
            "unsupported tool",
        ],
    )
}

fn provider(l: &str) -> bool {
    status_in(l, 500..=599)
        || status_in(l, 429..=429)
        || has(
            l,
            &[
                "overloaded",
                "internal server error",
                "bad gateway",
                "service unavailable",
                "gateway timeout",
                "at capacity",
                "api_error",
                "rate_limit_error",
                "too many requests",
            ],
        )
}

fn timeout(l: &str) -> bool {
    has(
        l,
        &["timed out", "timeout", "deadline exceeded", "etimedout"],
    )
}

fn network(l: &str) -> bool {
    has(
        l,
        &[
            "econnreset",
            "econnrefused",
            "enotfound",
            "eai_again",
            "ehostunreach",
            "enetunreach",
            "getaddrinfo",
            "fetch failed",
            "socket hang up",
            "connection error",
            "connection reset",
            "connection refused",
            "connection closed",
            "network error",
            "dns error",
            "error sending request",
            "tls handshake",
        ],
    )
}

// Each harness's own words, past the shared ones above.
const CLAUDE_AUTH: &[&str] = &["please run /login", "oauth token", "/login"];
const CLAUDE_CAP: &[&str] = &["claude ai usage limit reached"];
const CLAUDE_CONTEXT: &[&str] = &["prompt is too long"];
const CLAUDE_TOOL: &[&str] = &["tool use", "tool_use_id"];
const CLAUDE_PROVIDER: &[&str] = &["overloaded_error"];
const CLAUDE_TIMEOUT: &[&str] = &["request timed out"];
const CLAUDE_NETWORK: &[&str] = &["api error: connection"];
const CODEX_AUTH: &[&str] = &["codex login", "refresh token"];
const CODEX_CAP: &[&str] = &["you've hit your usage limit"];
const CODEX_CONTEXT: &[&str] = &["exceeds the context window"];
const CODEX_NETWORK: &[&str] = &["stream disconnected", "error sending request for url"];
const OPENCODE_AUTH: &[&str] = &["providerautherror"];
const OPENCODE_CONTEXT: &[&str] = &["contextoverflow"];
const OPENCODE_TOOL: &[&str] = &["invalidtoolarguments", "nosuchtool"];

#[cfg(test)]
mod tests;
