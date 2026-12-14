//! Usage limits: one normalized reading of how much of a login's usage
//! window is used, for every harness, and what a turn its limit refused
//! leaves behind.
//!
//! - A **reading** names the window (`five_hour`, `weekly`, or the CLI's own
//!   name), `used_pct` (0 to 100) and `reset_at` (UTC), each null when the
//!   harness doesn't say, and `status` as the harness words it (Claude's
//!   `allowed`, `allowed_warning`, `rejected`). Claude reports one with its
//!   `rate_limit_event` on every turn. Codex, run without `--json`, and
//!   OpenCode report none; their usage events carry `limit: null` and a
//!   `limit_reason` saying so, never nothing.
//! - A **refusal** is the reading a turn the limit ended gives: the receipt's
//!   error is `run.limit_reached` and its fault carries the reading, which
//!   the mail store records as `limit.reached` in the coordination log.
//! - The **last reading per login** is kept in the run folder,
//!   `limits/<login>.json`, for `agents status`. A login is the harness's
//!   own login on this machine, named by its harness: mdkg runs each
//!   harness under the one login it finds.
//!
//! Nothing here reads credentials or a harness's own files: only the turn's
//! output, as the harness printed it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use mdkg_session::Harness;

/// The window a harness names as five hours long.
pub const FIVE_HOUR: &str = "five_hour";
/// The window a harness names as seven days long.
pub const WEEKLY: &str = "weekly";

/// Why a Claude usage event has no limit reading.
pub const CLAUDE_NO_EVENT: &str = "Claude sent no rate_limit_event before this result";
/// Why a Codex usage event has no limit reading.
pub const CODEX_NONE: &str =
    "Codex runs without --json, and its text output reports no limit reading";
/// Why an OpenCode usage event has no limit reading.
pub const OPENCODE_NONE: &str = "OpenCode's output reports no limit reading";

/// The folder under the run folder that holds the last reading per login.
const FOLDER: &str = "limits";
/// The most bytes a kept reading may hold.
const MAX_BYTES: u64 = 16 << 10;

/// One window a harness reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Window {
    pub window: String,
    pub used_pct: Option<f64>,
    pub reset_at: Option<String>,
    pub status: Option<String>,
}

/// A normalized limit reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Reading {
    /// The window the harness names as the one that applies: `five_hour`,
    /// `weekly`, or the CLI's own name.
    pub window: Option<String>,
    /// How much of that window is used, 0 to 100.
    pub used_pct: Option<f64>,
    /// When the window resets (UTC).
    pub reset_at: Option<String>,
    /// The harness's own word: Claude's `allowed`, `allowed_warning` or
    /// `rejected`; `rejected` for any refusal.
    pub status: Option<String>,
    /// Every window the harness reported, the one above included.
    pub windows: Vec<Window>,
    /// Why a field above is null, when one is: the harness didn't say.
    pub reason: Option<String>,
}

/// A window's normalized name: Claude's `seven_day` and OpenCode's
/// `5 hour` become `weekly` and `five_hour`; any other is the CLI's own,
/// lowercased, `-` and spaces as `_`, kept to 40 letters, digits and `_`
/// (it reaches the coordination log).
pub fn window_name(cli: &str) -> String {
    let key = word(cli);
    match key.as_str() {
        "seven_day" | "7_day" | "7d" | "week" | "weekly" => WEEKLY.into(),
        "five_hour" | "5_hour" | "5h" => FIVE_HOUR.into(),
        "" => "unnamed".into(),
        _ => key,
    }
}

/// A harness's word (a window or status name) as a reading keeps it:
/// lowercased, `-` and spaces as `_`, at most 40 letters, digits and `_`.
fn word(text: &str) -> String {
    text.trim()
        .to_ascii_lowercase()
        .replace(['-', ' '], "_")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(40)
        .collect()
}

/// A 0-to-1 share as a percentage, to two places.
fn pct(share: f64) -> f64 {
    (share * 10_000.0).round() / 100.0
}

/// Epoch seconds as mdkg writes times.
fn at(secs: u64) -> String {
    mdkg_format::time::rfc3339_ms(secs.saturating_mul(1000))
}

/// The login a harness's turns run under: the harness's own, named by it.
pub fn login(h: Harness) -> String {
    h.as_str().to_string()
}

/// Why a usage event of `h` has no reading.
pub fn none_reason(h: Harness) -> &'static str {
    match h {
        Harness::Claude => CLAUDE_NO_EVENT,
        Harness::Codex => CODEX_NONE,
        Harness::OpenCode => OPENCODE_NONE,
    }
}

/// Claude's `rate_limit_event`, normalized; `None` for any other line. The
/// window is its `rateLimitType`; `used_pct` comes from that window's
/// `utilization` in `unifiedWindows`, else the event's own.
pub fn claude_event(v: &Value) -> Option<Reading> {
    if v.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return None;
    }
    let info = v.get("rate_limit_info")?;
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(word);
    let cli_window = str_of(info, "rateLimitType");
    let unified = info.get("unifiedWindows").and_then(Value::as_object);
    let windows: Vec<Window> = unified
        .into_iter()
        .flatten()
        .map(|(name, w)| Window {
            window: window_name(name),
            used_pct: w.get("utilization").and_then(Value::as_f64).map(pct),
            reset_at: w.get("resetsAt").and_then(Value::as_u64).map(at),
            status: str_of(w, "status"),
        })
        .collect();
    let binding = cli_window
        .as_deref()
        .and_then(|name| unified.and_then(|u| u.get(name)));
    let used_pct = binding
        .and_then(|w| w.get("utilization"))
        .or_else(|| info.get("utilization"))
        .and_then(Value::as_f64)
        .map(pct);
    let reading = Reading {
        window: cli_window.as_deref().map(window_name),
        used_pct,
        reset_at: info.get("resetsAt").and_then(Value::as_u64).map(at),
        status: str_of(info, "status"),
        windows,
        reason: None,
    };
    Some(with_reason(reading, "Claude's rate_limit_event"))
}

/// Notes which fields `source` left out, so a null is never unexplained.
fn with_reason(mut r: Reading, source: &str) -> Reading {
    let missing: Vec<&str> = [
        ("window", r.window.is_none()),
        ("used_pct", r.used_pct.is_none()),
        ("reset_at", r.reset_at.is_none()),
    ]
    .into_iter()
    .filter_map(|(name, gone)| gone.then_some(name))
    .collect();
    r.reason = (!missing.is_empty()).then(|| format!("{source} gives no {}", missing.join(", ")));
    r
}

/// The last reading in a turn's structured output, for any harness: only
/// Claude reports one.
pub fn last_reading(h: Harness, lines: &[String]) -> Option<Reading> {
    if h != Harness::Claude {
        return None;
    }
    lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter_map(|v| claude_event(&v))
        .next_back()
}

/// The limit a refused turn hit, from its output: `lines` are its stdout
/// lines, `final_line` its final error line. Always a reading, `status`
/// `rejected`, with a reason for each field the harness left out.
pub fn refusal(h: Harness, lines: &[String], final_line: Option<&str>) -> Reading {
    let parsed: Vec<Value> = lines
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .collect();
    let empty = |window: Option<String>| Reading {
        window,
        used_pct: None,
        reset_at: None,
        status: Some("rejected".into()),
        windows: Vec::new(),
        reason: None,
    };
    match h {
        Harness::Claude => {
            if let Some(r) = parsed
                .iter()
                .filter_map(claude_event)
                .rfind(|r| r.status.as_deref() == Some("rejected"))
            {
                return r;
            }
            // No rejected event: the window from its limit wording.
            let text = parsed
                .iter()
                .rev()
                .find(|v| v.get("type").and_then(Value::as_str) == Some("result"))
                .and_then(|v| v.get("result").and_then(Value::as_str))
                .or(final_line)
                .unwrap_or_default();
            with_reason(
                empty(claude_text_window(text)),
                "Claude's limit text, with no rejected rate_limit_event,",
            )
        }
        Harness::OpenCode => {
            let window = parsed
                .iter()
                .rev()
                .filter(|v| v.get("type").and_then(Value::as_str) == Some("error"))
                .find_map(opencode_limit_name)
                .map(|n| window_name(&n));
            with_reason(empty(window), "OpenCode's quota error")
        }
        Harness::Codex => with_reason(empty(None), "Codex's limit error"),
    }
}

/// The window Claude's limit wording names: `weekly` for "You've hit your
/// weekly limit", `five_hour` for "You've hit your 5-hour limit", and none
/// for any other wording (such as a `48-hour` limit). Only these constants
/// leave here: the wording's own digits never reach a reading, so none
/// reach the diagnostic, the receipt or the kept record.
fn claude_text_window(text: &str) -> Option<String> {
    let rest = ["You've hit your ", "You\u{2019}ve hit your "]
        .iter()
        .find_map(|p| text.trim().strip_prefix(p))?;
    if rest.starts_with("weekly limit") {
        return Some(WEEKLY.into());
    }
    rest.starts_with("5-hour limit").then(|| FIVE_HOUR.into())
}

/// The `limitName` in an OpenCode quota error's response body
/// (`metadata.limitName`, such as `5 hour`), in either of its error forms.
fn opencode_limit_name(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    [e.pointer("/response/body"), e.pointer("/data/responseBody")]
        .into_iter()
        .flatten()
        .find_map(|body| {
            let parsed;
            let body = match body.as_str() {
                Some(text) => {
                    parsed = serde_json::from_str::<Value>(text).ok()?;
                    &parsed
                }
                None => body,
            };
            body.pointer("/metadata/limitName")
                .and_then(Value::as_str)
                .map(String::from)
        })
}

/// The last reading a login gave, as `agents status` shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Kept {
    pub login: String,
    pub harness: Harness,
    /// The agent whose turn gave it.
    pub agent: String,
    pub turn: u64,
    /// When the launcher read it (UTC).
    pub at: String,
    /// Whether the limit refused that turn (`run.limit_reached`).
    pub reached: bool,
    pub reading: Reading,
}

fn folder(dir: &Path) -> PathBuf {
    dir.join(FOLDER)
}

/// Records a turn's reading as the last one for the harness's login.
pub fn keep_reading(
    dir: &Path,
    harness: Harness,
    agent: &str,
    turn: u64,
    reached: bool,
    reading: Reading,
) -> std::io::Result<()> {
    keep(
        dir,
        &Kept {
            login: login(harness),
            harness,
            agent: agent.to_string(),
            turn,
            at: mdkg_format::time::rfc3339_ms(mdkg_format::time::now_ms()),
            reached,
            reading,
        },
    )
}

/// Keeps `kept` as its login's last reading. Best effort: a failure only
/// costs `agents status` the reading.
fn keep(dir: &Path, kept: &Kept) -> std::io::Result<()> {
    let text = serde_json::to_vec(kept).map_err(std::io::Error::other)?;
    write_kept(
        &folder(dir),
        &mdkg_session::state::file_name(&kept.login),
        &text,
    )
}

/// Writes `<folder>/<name>.json` whole, private to this user, by a rename
/// from a temporary file: a reader sees the old file or the new one.
pub(super) fn write_kept(folder: &Path, name: &str, text: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    // Never through a link: the file would land elsewhere.
    if std::fs::symlink_metadata(folder)?.file_type().is_symlink() {
        return Err(std::io::Error::other(format!(
            "{} is a link",
            folder.display()
        )));
    }
    let path = folder.join(format!("{name}.json"));
    let tmp = folder.join(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        mdkg_format::time::now_ms()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let written = file.write_all(text).and_then(|()| file.sync_all());
    drop(file);
    match written.and_then(|()| std::fs::rename(&tmp, &path)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Every login's last reading, by login, and a problem for each file that
/// couldn't be read. None kept is an empty list.
pub fn kept(dir: &Path) -> (Vec<Kept>, Vec<String>) {
    use std::io::Read as _;
    let mut out = Vec::new();
    let mut problems = Vec::new();
    let entries = match std::fs::read_dir(folder(dir)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (out, problems),
        Err(e) => return (out, vec![format!("limit readings unavailable: {e}")]),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let read = (|| {
            if !std::fs::symlink_metadata(&path)?.is_file() {
                return Err(std::io::Error::other("not a file"));
            }
            let mut text = Vec::new();
            std::fs::File::open(&path)?
                .take(MAX_BYTES)
                .read_to_end(&mut text)?;
            serde_json::from_slice::<Kept>(&text).map_err(std::io::Error::other)
        })();
        match read {
            Ok(k) => out.push(k),
            Err(e) => problems.push(format!("{name}: {e}")),
        }
    }
    out.sort_by(|a, b| a.login.cmp(&b.login));
    (out, problems)
}

/// A login's limit as `agents status` shows it: its last reading, or why
/// there's none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LoginStatus {
    pub login: String,
    /// The last reading this login gave; null when none was kept.
    pub last: Option<Kept>,
    /// Why `last` is null.
    pub reason: Option<String>,
}

/// One entry per login: each kept reading, and each harness of `harnesses`
/// with none, saying why. Sorted by login; problems as in [`kept`].
pub fn status(dir: &Path, harnesses: &[Harness]) -> (Vec<LoginStatus>, Vec<String>) {
    let (kept, problems) = kept(dir);
    let mut out: Vec<LoginStatus> = kept
        .into_iter()
        .map(|k| LoginStatus {
            login: k.login.clone(),
            last: Some(k),
            reason: None,
        })
        .collect();
    for h in harnesses {
        let name = login(*h);
        if out.iter().any(|s| s.login == name) {
            continue;
        }
        let reason = match h {
            Harness::Claude => "no Claude turn has reported a limit reading yet".to_string(),
            other => format!(
                "{}; a refusal is kept when one happens",
                none_reason(*other)
            ),
        };
        out.push(LoginStatus {
            login: name,
            last: None,
            reason: Some(reason),
        });
    }
    out.sort_by(|a, b| a.login.cmp(&b.login));
    out.dedup_by(|a, b| a.login == b.login);
    (out, problems)
}

#[cfg(test)]
pub(crate) mod tests;
