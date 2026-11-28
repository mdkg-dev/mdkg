//! Each turn as OpenTelemetry spans (OTLP/JSON), appended to a local file
//! when the config's `telemetry.otlp_file` names one (off by default).
//!
//! - One line per turn: an OTLP `ExportTraceServiceRequest` in its JSON
//!   form, as the OpenTelemetry Collector's file exporter writes and its
//!   file receiver reads.
//! - A span for the turn, from its journal's `turn.started` to
//!   `turn.ended`: the agent, role, harness, turn id and number, outcome,
//!   session, model, effort, and the receipt's usage block.
//! - A child span per tool call, from `tool.started` to `tool.ended`: its
//!   class, name, whether it succeeded and how long it took. Never its
//!   arguments, text or paths: the journal's tool summary isn't read.
//! - The turn's trace id is its turn id (a UUID), so a turn's spans are
//!   found by its id; its span id and its tools' are derived from it.
//! - The file is the operator's, kept past the journals' last 3 turns. It
//!   rotates when the next line would take it past `otlp_rotate_bytes`
//!   (64 MiB by default) or it is older than `otlp_rotate_days` (7): the
//!   file becomes `<file>.1`, replacing the one before, under a lock on
//!   `<file>.lock` that every append takes.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use mdkg_format::settings::{self, Input, Layer};
use serde_json::{Map, Value, json};

use mdkg_session::RunError;
use mdkg_session::journal::Event;
use mdkg_session::otlp::{Export, from_config};

/// The span kind `INTERNAL`.
const INTERNAL: u8 = 1;
/// Status codes.
const STATUS_OK: u8 = 1;
const STATUS_ERROR: u8 = 2;
/// The supervisor's export and warnings about values it ignored:
/// `telemetry` from the user config (`$XDG_CONFIG_HOME/mdkg/config.json`,
/// else `~/.config/mdkg/config.json`), where any file may be named, else
/// from the committed config, where only a file under the run folder may.
///
/// - The machine-local layer (`<git common dir>/mdkg/config.local.json`)
///   is ignored with a warning: a worker can write that folder, and could
///   otherwise aim the supervisor's appends and renames at any file.
/// - A committed absolute file is refused: every clone that pulls it would
///   write and rotate there.
pub fn load(root: &Path, committed: &Value) -> Result<(Option<Export>, Vec<String>), RunError> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let git_dir = std::env::var_os("GIT_DIR").map(PathBuf::from);
    let git_common = std::env::var_os("GIT_COMMON_DIR").map(PathBuf::from);
    let cwd = std::env::current_dir()
        .map_err(|e| RunError::io("can't determine the current directory", e))?;
    load_with(
        root,
        committed,
        settings::Environment {
            home: home.as_deref(),
            xdg_config_home: xdg.as_deref(),
            git: Some(settings::git::Environment {
                cwd: &cwd,
                dir: git_dir.as_deref(),
                common_dir: git_common.as_deref(),
            }),
        },
    )
}

/// [`load`] with explicit environment inputs.
pub fn load_with(
    root: &Path,
    committed: &Value,
    environment: settings::Environment<'_>,
) -> Result<(Option<Export>, Vec<String>), RunError> {
    let paths = settings::Paths::discover(root, environment).map_err(|e| {
        RunError::usage(
            "config.invalid",
            format!("can't find the config layers: {e}"),
        )
    })?;
    let read = |layer: Layer, path: &Option<PathBuf>| -> Result<Option<Value>, RunError> {
        let Some(path) = path else { return Ok(None) };
        Input::read(layer, path)
            .map(|input| input.map(|i| i.value))
            .map_err(|e| {
                RunError::usage(
                    "config.invalid",
                    format!("can't read {}: {e}", path.display()),
                )
            })
    };
    // An unreadable local file is the layer loader's to report; here only
    // a value it holds matters.
    let local = read(Layer::Local, &paths.local).ok().flatten();
    let user = read(Layer::User, &paths.user)?;
    choose(user.as_ref(), committed, local.as_ref())
}

/// [`load`]'s rule on the three layers' values.
pub fn choose(
    user: Option<&Value>,
    committed: &Value,
    local: Option<&Value>,
) -> Result<(Option<Export>, Vec<String>), RunError> {
    let mut warnings = Vec::new();
    if local
        .and_then(|l| l.get("telemetry"))
        .is_some_and(|t| !t.is_null())
    {
        warnings.push(
            "telemetry in the machine-local config is ignored: a turn can write that file; set it in your user config or the committed config"
                .to_owned(),
        );
    }
    if let Some(export) = user.map(from_config).transpose()?.flatten() {
        return Ok((Some(export), warnings));
    }
    match from_config(committed)? {
        Some(export) if export.path.is_absolute() => Err(RunError::usage(
            "config.invalid",
            format!(
                "telemetry.otlp_file {} in the committed config must be relative, under the run folder: an absolute file is set in your user config",
                export.path.display()
            ),
        )),
        export => Ok((export, warnings)),
    }
}

/// What the turn span names besides its journal.
#[derive(Debug, Clone, Default)]
pub struct TurnInfo<'a> {
    pub agent: &'a str,
    pub role: &'a str,
    pub harness: &'a str,
    pub turn_id: &'a str,
    /// How the turn ended, as its index's end line says.
    pub outcome: &'a str,
    /// The session the agent holds after the turn, when its usage names none.
    pub session: Option<&'a str>,
    /// The receipt's usage block, once the harness started.
    pub usage: Option<&'a Value>,
}

fn nanos(ms: u64) -> String {
    (u128::from(ms) * 1_000_000).to_string()
}

fn attr(key: &str, value: Value) -> Option<Value> {
    let v = match value {
        Value::String(s) => json!({"stringValue": s}),
        Value::Bool(b) => json!({"boolValue": b}),
        Value::Number(n) if n.is_u64() || n.is_i64() => json!({"intValue": n.to_string()}),
        Value::Number(n) => json!({"doubleValue": n}),
        _ => return None,
    };
    Some(json!({"key": key, "value": v}))
}

/// The trace id of a turn: its UUID's 32 hex digits.
fn trace_id(turn_id: &str) -> Option<String> {
    Some(uuid::Uuid::parse_str(turn_id).ok()?.simple().to_string())
}

/// Span ids: the turn's from its UUID's last 8 bytes, its `n`th tool's
/// that XOR `n` (never zero, never the turn's).
fn span_id(turn_id: &str, n: u64) -> Option<String> {
    let bytes = uuid::Uuid::parse_str(turn_id).ok()?.into_bytes();
    let base = u64::from_be_bytes(bytes[8..].try_into().ok()?);
    let mut id = base ^ n;
    if id == 0 {
        id = !n;
    }
    Some(format!("{id:016x}"))
}

/// A tool call as its journal gives it.
struct Call {
    class: String,
    name: String,
    call_id: Option<String>,
    start: u64,
    end: Option<(u64, Option<bool>)>,
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Pairs each `tool.ended` with its `tool.started`: by `call_id`, else the
/// oldest open call of the same name without one.
fn calls(events: &[Event]) -> Vec<Call> {
    let mut calls: Vec<Call> = Vec::new();
    for e in events {
        let Some(at) = mdkg_format::time::parse_rfc3339_ms(&e.time) else {
            continue;
        };
        let call_id = e
            .data
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        match e.kind.as_str() {
            "tool.started" => calls.push(Call {
                class: text(&e.data, "class"),
                name: text(&e.data, "name"),
                call_id,
                start: at,
                end: None,
            }),
            "tool.ended" => {
                let name = text(&e.data, "name");
                let open = calls.iter_mut().find(|c| {
                    c.end.is_none()
                        && match &call_id {
                            Some(id) => c.call_id.as_deref() == Some(id),
                            None => c.call_id.is_none() && c.name == name,
                        }
                });
                let ok = e.data.get("ok").and_then(Value::as_bool);
                if let Some(c) = open {
                    c.end = Some((at.max(c.start), ok));
                }
            }
            _ => {}
        }
    }
    calls
}

/// The turn's OTLP/JSON request: its span and its tool calls' spans. None
/// when the journal has no `turn.started` or the turn id isn't a UUID.
pub fn request(info: &TurnInfo<'_>, events: &[Event]) -> Option<Value> {
    let trace = trace_id(info.turn_id)?;
    let turn_span = span_id(info.turn_id, 0)?;
    let started = events.iter().find(|e| e.kind == "turn.started")?;
    let start = mdkg_format::time::parse_rfc3339_ms(&started.time)?;
    let last = events
        .iter()
        .filter_map(|e| mdkg_format::time::parse_rfc3339_ms(&e.time))
        .max();
    let end = events
        .iter()
        .find(|e| e.kind == "turn.ended")
        .and_then(|e| mdkg_format::time::parse_rfc3339_ms(&e.time))
        .or(last)
        .unwrap_or(start)
        .max(start);
    let number = started.data.get("number").cloned().unwrap_or(Value::Null);

    let mut attrs: Vec<Value> = [
        ("mdkg.agent", json!(info.agent)),
        ("mdkg.role", json!(info.role)),
        ("mdkg.harness", json!(info.harness)),
        ("mdkg.turn.id", json!(info.turn_id)),
        ("mdkg.turn.number", number),
        ("mdkg.turn.outcome", json!(info.outcome)),
        ("mdkg.turn.duration_ms", json!(end - start)),
    ]
    .into_iter()
    .filter_map(|(k, v)| attr(k, v))
    .collect();
    let usage = info.usage.and_then(Value::as_object);
    let session = usage
        .and_then(|u| u.get("session_id"))
        .and_then(Value::as_str)
        .or(info.session);
    attrs.extend(session.and_then(|s| attr("mdkg.session.id", json!(s))));
    if let Some(usage) = usage {
        attrs.extend(usage_attrs(usage));
    }

    let failed = matches!(info.outcome, "failed" | "not_started");
    let mut spans = vec![json!({
        "traceId": trace,
        "spanId": turn_span,
        "name": "mdkg.turn",
        "kind": INTERNAL,
        "startTimeUnixNano": nanos(start),
        "endTimeUnixNano": nanos(end),
        "attributes": attrs,
        "status": {"code": if failed { STATUS_ERROR } else { STATUS_OK }},
    })];
    for (n, c) in (1u64..).zip(calls(events)) {
        let (stop, ok) = c.end.unwrap_or((end.max(c.start), None));
        let mut attrs: Vec<Value> = [
            ("mdkg.tool.class", json!(c.class)),
            ("mdkg.tool.name", json!(c.name)),
            ("mdkg.tool.duration_ms", json!(stop - c.start)),
            ("mdkg.tool.ended", json!(c.end.is_some())),
        ]
        .into_iter()
        .filter_map(|(k, v)| attr(k, v))
        .collect();
        attrs.extend(ok.and_then(|ok| attr("mdkg.tool.ok", json!(ok))));
        let status = match ok {
            Some(true) => json!({"code": STATUS_OK}),
            Some(false) => json!({"code": STATUS_ERROR}),
            None => json!({}),
        };
        spans.push(json!({
            "traceId": trace,
            "spanId": span_id(info.turn_id, n)?,
            "parentSpanId": turn_span,
            "name": format!("mdkg.tool {}", c.class),
            "kind": INTERNAL,
            "startTimeUnixNano": nanos(c.start),
            "endTimeUnixNano": nanos(stop),
            "attributes": attrs,
            "status": status,
        }));
    }
    Some(json!({"resourceSpans": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "mdkg"}},
        ]},
        "scopeSpans": [{
            "scope": {"name": "mdkg.turn", "version": env!("CARGO_PKG_VERSION")},
            "spans": spans,
        }],
    }]}))
}

/// The usage block as attributes: each part that has a value as
/// `mdkg.usage.<part>` (model and effort as `mdkg.model` and
/// `mdkg.effort`), and every `breakdown` entry as
/// `mdkg.usage.breakdown.<part>`, so a null part still says why.
fn usage_attrs(usage: &Map<String, Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for part in super::usage::PARTS {
        if part == "session_id" {
            continue;
        }
        if let Some(v) = usage.get(part) {
            out.extend(attr(&format!("mdkg.usage.{part}"), v.clone()));
        }
    }
    for (part, key) in [("model", "mdkg.model"), ("effort", "mdkg.effort")] {
        if let Some(v) = usage.get(part) {
            out.extend(attr(key, v.clone()));
        }
    }
    if let Some(b) = usage.get("breakdown").and_then(Value::as_object) {
        for (part, why) in b {
            out.extend(attr(&format!("mdkg.usage.breakdown.{part}"), why.clone()));
        }
    }
    out
}

/// The launcher's writes to an [`Export`]'s file (the type and its
/// config parsing are [`mdkg_session::otlp`]'s).
pub trait Append {
    /// Appends one turn's request as a line, rotating the file first when
    /// that line would take it past its size, or it's past its age.
    ///
    /// - A relative file's folders under the run folder are made here, and
    ///   none of them, nor the file, may be a link or `..`. An absolute file
    ///   is the operator's choice of place; only its last part must not be
    ///   a link.
    /// - Supervisors and agents share the file, so each append and rotation
    ///   holds an exclusive lock on `<file>.lock`: one rotation at a time,
    ///   and no generation is renamed over another's.
    /// - A line an earlier write left unfinished is ended first, so the
    ///   next turn's line still parses.
    fn append(&self, dir: &Path, request: &Value) -> std::io::Result<PathBuf> {
        self.append_waiting(dir, request, LOCK_WAIT)
    }

    /// [`Export::append`], waiting at most `wait` for the lock: a turn's
    /// end never stalls behind another supervisor stuck holding it, and
    /// its export is skipped instead, with the error its caller warns of.
    fn append_waiting(
        &self,
        dir: &Path,
        request: &Value,
        wait: Duration,
    ) -> std::io::Result<PathBuf>;
}

impl Append for Export {
    fn append_waiting(
        &self,
        dir: &Path,
        request: &Value,
        wait: Duration,
    ) -> std::io::Result<PathBuf> {
        let path = self.file(dir);
        let mut line = serde_json::to_vec(request).map_err(std::io::Error::other)?;
        line.push(b'\n');
        if self.path.is_absolute() {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
                && !parent.exists()
            {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
        } else {
            folders_without_links(dir, &self.path)?;
        }
        let mut lock_path = path.clone().into_os_string();
        lock_path.push(".lock");
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&lock_path)?;
        take_lock(&lock, &lock_path, wait)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(not_a_file(&path));
            }
            Ok(meta) => {
                let full = meta.len() > 0
                    && meta.len().saturating_add(line.len() as u64) > self.rotate_bytes;
                let old = meta
                    .created()
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age > self.rotate_age);
                if full || old {
                    let mut rotated = path.clone().into_os_string();
                    rotated.push(".1");
                    fs::rename(&path, rotated)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut file = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&path)?;
        let len = file.metadata()?.len();
        if len > 0 {
            let mut last = [0u8; 1];
            std::os::unix::fs::FileExt::read_exact_at(&file, &mut last, len - 1)?;
            if last[0] != b'\n' {
                line.insert(0, b'\n');
            }
        }
        // One write per turn, under the lock, so no two lines interleave.
        file.write_all(&line)?;
        Ok(path)
    }
}

/// How long a turn's end waits for the span file's lock before it skips
/// that export.
const LOCK_WAIT: Duration = Duration::from_secs(5);

fn take_lock(lock: &fs::File, path: &std::ffi::OsStr, wait: Duration) -> std::io::Result<()> {
    let until = std::time::Instant::now() + wait;
    loop {
        #[expect(
            clippy::disallowed_methods,
            reason = "serializes appends to the turn spool"
        )]
        let acquired = lock.try_lock();
        match acquired {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::Error(e)) => return Err(e),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() >= until => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "{} stayed locked for {} ms, so this turn's spans were skipped",
                        Path::new(path).display(),
                        wait.as_millis()
                    ),
                ));
            }
            Err(fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn not_a_file(path: &Path) -> std::io::Error {
    std::io::Error::other(format!("{} is not a regular file", path.display()))
}

/// Makes the folders of `relative` under `dir`, one at a time, refusing a
/// `..`, an absolute part, or a folder that is a link (made or found).
fn folders_without_links(dir: &Path, relative: &Path) -> std::io::Result<()> {
    use std::path::Component;
    let mut parts = Vec::new();
    for c in relative.components() {
        match c {
            Component::Normal(part) => parts.push(part),
            Component::CurDir => {}
            _ => {
                return Err(std::io::Error::other(format!(
                    "telemetry.otlp_file {} must stay under the run folder",
                    relative.display()
                )));
            }
        }
    }
    let mut at = dir.to_path_buf();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        at.push(part);
        match fs::DirBuilder::new().mode(0o700).create(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let meta = fs::symlink_metadata(&at)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::other(format!(
                "{} is not a folder",
                at.display()
            )));
        }
    }
    Ok(())
}

/// Exports a finished turn: reads its journal, builds its spans and
/// appends them. Nothing to export (no journal, no `turn.started`) is fine.
pub fn export(cfg: &Export, dir: &Path, info: &TurnInfo<'_>) -> Result<(), String> {
    let events = match mdkg_session::journal::read(dir, info.agent, info.turn_id) {
        Ok(Some(events)) => events,
        Ok(None) => return Ok(()),
        Err(e) => return Err(format!("can't read the turn's journal: {e}")),
    };
    let Some(request) = request(info, &events) else {
        return Ok(());
    };
    cfg.append(dir, &request)
        .map(|_| ())
        .map_err(|e| format!("can't append the turn's spans: {e}"))
}

#[cfg(test)]
mod tests;
