//! The MCP corpus: what `<bin> mcp` answers to `initialize` and
//! `tools/list` (the server's instructions, and every tool's name,
//! description and input and output schemas), gathered in a disposable
//! sandbox, or a corpus file given as is.
//!
//! The server runs with a cleared environment: the caller's PATH, a
//! sandbox HOME and XDG folders, `GIT_CONFIG_GLOBAL=/dev/null` and
//! `GIT_CONFIG_NOSYSTEM=1`, in a fresh repository in the sandbox, so it
//! never sees a live store or the user's own configuration. Its input is
//! the three newline-delimited JSON-RPC messages `mdkg mcp` reads, then
//! end of input. The probe runs with a timeout and bounded output.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use std::time::Duration;

use mdkg_session::bounded::run_bounded;
use serde_json::Value;

use super::LeakError;

/// The most bytes read from the server, or from a corpus file.
pub const MAX_CORPUS: usize = 64 << 20;

const REQUESTS: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"mdkg-xtask-leaks","version":"1"}}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
    "\n",
);

/// A disposable folder, removed on drop, and the commands run in it with
/// a cleared environment.
#[derive(Debug)]
pub(crate) struct Sandbox {
    tmp: crate::env::PrivateTmp,
    path: OsString,
}

impl Sandbox {
    /// A new sandbox under the system's temporary folder; `path` is the
    /// PATH its commands get.
    pub(crate) fn new(path: &OsStr) -> std::io::Result<Self> {
        Ok(Self {
            tmp: crate::env::PrivateTmp::in_temp_dir()?,
            path: path.to_owned(),
        })
    }

    /// The sandbox's folder.
    pub(crate) fn dir(&self) -> &Path {
        &self.tmp.path
    }

    /// `program`, with only PATH, `HOME=home`, the XDG folders under
    /// `home`, a TMPDIR in the sandbox and `GIT_CONFIG_NOSYSTEM=1` in its
    /// environment: no `GIT_*` or `MDKG_*` variable of the caller's.
    pub(crate) fn command(&self, program: impl AsRef<OsStr>, home: &Path) -> Command {
        let mut command = crate::check::command(program);
        command
            .env_clear()
            .env("PATH", &self.path)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("TMPDIR", self.dir())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null());
        command
    }

    /// Makes the folder `name` in the sandbox.
    pub(crate) fn mkdir(&self, name: &str) -> std::io::Result<PathBuf> {
        let dir = self.dir().join(name);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

fn corpus_error(why: impl Into<String>) -> LeakError {
    LeakError::Corpus(why.into())
}

/// The raw response and its decoded messages, with their starting lines.
#[derive(Debug)]
pub struct Corpus {
    pub(super) raw: String,
    pub(super) messages: Vec<(usize, Value)>,
}

/// Starts `<bin> mcp` in a sandbox and validates the response.
pub fn from_bin(bin: &Path, path: &OsStr, timeout: Duration) -> Result<Corpus, LeakError> {
    // The server runs in the sandbox's repository: a relative path would
    // name another file there.
    let bin = &bin
        .canonicalize()
        .map_err(|e| corpus_error(format!("{}: {e}", bin.display())))?;
    let sandbox = Sandbox::new(path).map_err(|e| corpus_error(format!("sandbox: {e}")))?;
    let made = (|| Ok::<_, std::io::Error>((sandbox.mkdir("home")?, sandbox.mkdir("repo")?)))();
    let (home, repo) = made.map_err(|e| corpus_error(format!("sandbox: {e}")))?;
    let mut git = sandbox.command("git", &home);
    git.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["init", "-q"])
        .arg(&repo);
    let git = run_bounded(&mut git, None, 64 << 10, timeout)
        .map_err(|e| corpus_error(format!("git init: {e}")))?;
    if !git.status.success() {
        return Err(corpus_error(format!("git init: {}", git.status)));
    }

    let mut server = sandbox.command(bin, &home);
    server
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&repo)
        .arg("--root")
        .arg(&repo)
        .args(["--as", "release-gate", "mcp"]);
    let out = run_bounded(
        &mut server,
        Some(REQUESTS.as_bytes()),
        MAX_CORPUS as u64,
        timeout,
    )
    .map_err(|e| corpus_error(format!("mcp: {e}")))?;
    if !out.status.success() {
        return Err(corpus_error(format!("mcp exited {}", out.status)));
    }
    let raw =
        String::from_utf8(out.stdout).map_err(|_| corpus_error("mcp wrote non-UTF-8 output"))?;
    answers(raw)
}

fn decode(text: &str) -> Result<Value, LeakError> {
    crate::strict_json::parse(text).map_err(|e| {
        corpus_error(format!(
            "not JSON at line {}, column {}",
            e.line(),
            e.column()
        ))
    })
}

/// Validates the newline-delimited server response.
pub fn answers(raw: String) -> Result<Corpus, LeakError> {
    let mut messages = Vec::new();
    let mut init = None;
    let mut list = None;
    for (line, text) in raw
        .lines()
        .enumerate()
        .filter(|(_, text)| !text.trim().is_empty())
    {
        let message = decode(text)?;
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(corpus_error("a message isn't JSON-RPC 2.0"));
        }
        let slot = match message.get("id").and_then(Value::as_i64) {
            Some(1) => Some(&mut init),
            Some(2) => Some(&mut list),
            _ => None,
        };
        if let Some(slot) = slot {
            if message.get("error").is_some() {
                return Err(corpus_error("the server answered an error"));
            }
            if slot.replace(messages.len()).is_some() {
                return Err(corpus_error("the server answered one request twice"));
            }
        }
        messages.push((line + 1, message));
    }
    let init = init.ok_or_else(|| corpus_error("no answer to initialize"))?;
    let list = list.ok_or_else(|| corpus_error("no answer to tools/list"))?;
    if !messages[init].1["result"].is_object() {
        return Err(corpus_error("initialize answered no result object"));
    }
    tool_list(&messages[list].1["result"])?;
    Ok(Corpus { raw, messages })
}

fn tool_list(result: &Value) -> Result<(), LeakError> {
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| corpus_error("tools/list answered no tool list"))?;
    if tools.is_empty() {
        return Err(corpus_error("tools/list answered no tools"));
    }
    if result
        .get("nextCursor")
        .is_some_and(|cursor| !cursor.is_null())
    {
        return Err(corpus_error(
            "tools/list has an unscanned continuation (nextCursor)",
        ));
    }
    for tool in tools {
        if tool
            .get("name")
            .and_then(Value::as_str)
            .is_none_or(|name| name.trim().is_empty())
        {
            return Err(corpus_error("a listed tool has no name"));
        }
        let schema = &tool["inputSchema"];
        if schema.get("type").and_then(Value::as_str) != Some("object")
            || schema
                .get("properties")
                .is_some_and(|properties| !properties.is_object())
        {
            return Err(corpus_error(
                "a listed tool has no valid object inputSchema",
            ));
        }
    }
    Ok(())
}

/// Validates a plain tools/list object or a newline-delimited response.
pub fn parse(raw: String) -> Result<Corpus, LeakError> {
    if raw.trim().is_empty() {
        return Err(corpus_error("the corpus is empty"));
    }
    if let Ok(value) = decode(&raw)
        && value.get("jsonrpc").is_none()
    {
        tool_list(&value)?;
        let line = raw
            .lines()
            .take_while(|line| line.trim().is_empty())
            .count()
            + 1;
        return Ok(Corpus {
            raw,
            messages: vec![(line, value)],
        });
    }
    answers(raw)
}

/// A corpus file's text: UTF-8, not empty, at most [`MAX_CORPUS`] bytes,
/// and either a complete tool list or the server response.
pub fn from_file(file: &Path) -> Result<Corpus, LeakError> {
    let unreadable = |why: String| LeakError::Unreadable {
        surface: file.display().to_string(),
        why,
    };
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .and_then(|f| f.take(MAX_CORPUS as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| unreadable(e.to_string()))?;
    if bytes.len() > MAX_CORPUS {
        return Err(unreadable(format!("over {MAX_CORPUS} bytes")));
    }
    let raw = String::from_utf8(bytes).map_err(|_| corpus_error("the corpus isn't UTF-8"))?;
    parse(raw)
}
