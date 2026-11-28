//! A turn's own usage: its tokens and cost alone, the session's running
//! totals beside them, and in the receipt its model, effort and times.
//!
//! - Claude's `total_cost_usd` and Codex's `tokens used` count are the
//!   session's running totals, so a resumed session's turn is the
//!   difference from the session's total at the end of its last turn. That
//!   total is kept per agent in the run folder, `usage/<agent>.json`, and
//!   seeds the next turn's parser ([`Seed`]). The next turn takes it
//!   ([`prior`]), so a turn that keeps no total of its own leaves none, and
//!   the one after can't subtract an older one.
//! - A session other than the one the turn resumed is new: its total is
//!   this turn's own. A resumed session with no kept total gives null, its
//!   `breakdown` part `unknown`.
//! - Every part is present: null where the harness can't give it, and
//!   `breakdown` says why (`unreported`: the harness never reports it;
//!   `unknown`: it does, but not for this turn). A part it gave is
//!   `reported`, or `derived` when it is a difference of session totals.
//!
//! Nothing here reads a harness's own files: only the turn's output.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use mdkg_session::Harness;

/// A part the harness gave as it is.
pub const REPORTED: &str = "reported";
/// A part that is the difference of two session totals.
pub const DERIVED: &str = "derived";
/// A part the harness never reports.
pub const UNREPORTED: &str = "unreported";
/// A part the harness reports, but not for this turn.
pub const UNKNOWN: &str = "unknown";
/// Model or effort from the agent's definition, not the harness's output.
pub const CONFIGURED: &str = "configured";

/// The usage event's parts, in order; each has a `breakdown` entry.
pub const PARTS: [&str; 9] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "total_tokens",
    "cost_usd",
    "session_cost_usd",
    "session_total_tokens",
    "session_id",
];

/// The folder under the run folder that holds each agent's last session
/// totals.
const FOLDER: &str = "usage";
/// The most bytes a kept total may hold.
const MAX_BYTES: u64 = 16 << 10;

/// A session's running totals at the end of an agent's last turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prior {
    pub session_id: String,
    pub session_cost_usd: Option<f64>,
    pub session_total_tokens: Option<u64>,
}

/// What a turn's parser starts from: the session it resumes, and that
/// session's totals when the last turn kept them.
#[derive(Debug, Clone, PartialEq)]
pub struct Seed {
    pub harness: Harness,
    pub prior: Option<Prior>,
    pub resumed: Option<String>,
}

impl Seed {
    /// A turn with no session to resume and no totals kept.
    pub fn fresh(harness: Harness) -> Self {
        Self {
            harness,
            prior: None,
            resumed: None,
        }
    }

    /// This turn's share of a session's running `total`: the difference
    /// from the kept total of the same session, or the whole total of a
    /// new session. `before` picks the kept total. Null and `unknown` when
    /// the harness gave no total, or the turn resumed a session whose
    /// total wasn't kept (or fell, which a running total can't).
    pub fn share<T>(
        &self,
        session: Option<&str>,
        total: Option<T>,
        before: impl Fn(&Prior) -> Option<T>,
    ) -> (Option<T>, &'static str)
    where
        T: Copy + PartialOrd + std::ops::Sub<Output = T>,
    {
        let Some(total) = total else {
            return (None, UNKNOWN);
        };
        if let Some(p) = self
            .prior
            .as_ref()
            .filter(|p| session == Some(p.session_id.as_str()))
        {
            return match before(p) {
                Some(b) if total >= b => (Some(total - b), DERIVED),
                _ => (None, UNKNOWN),
            };
        }
        match (session, self.resumed.as_deref()) {
            (Some(s), Some(r)) if s != r => (Some(total), REPORTED),
            (_, None) => (Some(total), REPORTED),
            _ => (None, UNKNOWN),
        }
    }

    /// After a usage reading, the session's totals are where the next
    /// one in the same turn starts.
    pub fn advance(&mut self, prior: Option<Prior>) {
        if let Some(p) = prior {
            self.resumed = Some(p.session_id.clone());
            self.prior = Some(p);
        }
    }
}

/// A usage event's data with every part null, each `breakdown` entry
/// saying why: `unreported` for what `h` never gives, `unknown` for the
/// rest.
pub fn blank(h: Harness) -> Value {
    let mut data = Map::new();
    let mut breakdown = Map::new();
    for part in PARTS {
        data.insert(part.into(), Value::Null);
        let why = if gives(h, part) { UNKNOWN } else { UNREPORTED };
        breakdown.insert(part.into(), why.into());
    }
    data.insert("breakdown".into(), Value::Object(breakdown));
    Value::Object(data)
}

/// Whether harness `h` reports `part` at all.
pub fn gives(h: Harness, part: &str) -> bool {
    match h {
        Harness::Claude => !matches!(part, "total_tokens" | "session_total_tokens"),
        Harness::Codex => matches!(part, "total_tokens" | "session_total_tokens" | "session_id"),
        Harness::OpenCode => !matches!(
            part,
            "total_tokens" | "session_cost_usd" | "session_total_tokens"
        ),
    }
}

/// Sets `part` of a usage event's data and its `breakdown` entry.
pub fn set(data: &mut Value, part: &str, value: Value, why: &str) {
    data[part] = value;
    data["breakdown"][part] = why.into();
}

/// The session totals a usage event's data names, to seed the next.
pub fn prior_of(data: &Value) -> Option<Prior> {
    Some(Prior {
        session_id: data["session_id"].as_str()?.to_string(),
        session_cost_usd: data["session_cost_usd"].as_f64(),
        session_total_tokens: data["session_total_tokens"].as_u64(),
    })
}

/// Where the turn ran: the harness's own words for its model and effort,
/// else the agent's definition's.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ran {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// The receipt's `usage` block: the turn's last usage event (or a blank
/// one), less its limit, plus its model, effort and times. `reported`
/// is what the harness's output named; `configured` the definition.
pub fn block(
    h: Harness,
    event: Option<Value>,
    reported: &Ran,
    configured: &Ran,
    started_ms: u64,
    ended_ms: u64,
) -> Value {
    let mut data = event.unwrap_or_else(|| blank(h));
    if let Some(map) = data.as_object_mut() {
        map.remove("limit");
        map.remove("limit_reason");
    }
    let pick = |r: &Option<String>, c: &Option<String>| match (r, c) {
        (Some(r), _) => (json!(r), REPORTED),
        (None, Some(c)) => (json!(c), CONFIGURED),
        (None, None) => (Value::Null, UNKNOWN),
    };
    let (model, why) = pick(&reported.model, &configured.model);
    set(&mut data, "model", model, why);
    let (effort, why) = pick(&reported.effort, &configured.effort);
    set(&mut data, "effort", effort, why);
    data["started_at"] = mdkg_format::time::rfc3339_ms(started_ms).into();
    data["ended_at"] = mdkg_format::time::rfc3339_ms(ended_ms).into();
    data["duration_ms"] = ended_ms.saturating_sub(started_ms).into();
    data
}

fn folder(dir: &Path) -> PathBuf {
    dir.join(FOLDER)
}

/// Takes the session totals `agent`'s last turn kept, if any: read, then
/// removed, so they seed only the turn right after the one that kept them.
/// A turn that ends with no reading, can't keep its own, or never ends
/// (the launcher stopped) leaves none, and the next turn's resumed parts
/// are `unknown`, never the difference from an older total. One that
/// can't be read, or can't be removed, is none.
pub fn prior(dir: &Path, agent: &str) -> Option<Prior> {
    use std::io::Read as _;
    let path = folder(dir).join(format!("{}.json", mdkg_session::state::file_name(agent)));
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let mut text = Vec::new();
    let read = std::fs::File::open(&path).and_then(|f| f.take(MAX_BYTES).read_to_end(&mut text));
    std::fs::remove_file(&path).ok()?;
    read.ok()?;
    serde_json::from_slice(&text).ok()
}

/// Keeps `agent`'s session totals for its next turn.
pub fn keep(dir: &Path, agent: &str, prior: &Prior) -> std::io::Result<()> {
    let text = serde_json::to_vec(prior).map_err(std::io::Error::other)?;
    super::limit::write_kept(&folder(dir), &mdkg_session::state::file_name(agent), &text)
}

#[cfg(test)]
mod tests;
