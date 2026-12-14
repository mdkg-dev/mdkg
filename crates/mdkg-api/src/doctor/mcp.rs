//! Doctor checks for the local MCP server in each enabled harness.

use std::ffi::OsStr;
use std::path::Path;

use mdkg_format::program::BIN;
use mdkg_session::Harness;
use serde_json::Value;

use super::{Check, CheckContext, Status, check, full::on_path};

/// A server command read from a projected config file, as doctor shows
/// it: `<redacted>` when it looks like a credential (an inline token, a
/// URL with a password), by the detector mail and the git hook use, or
/// when it holds whitespace. A command names one program; one with
/// arguments in it may carry a token no detector knows (`--token
/// <opaque>`). Checks compare the real value and redact it in the output.
fn shown_config_value(value: &str) -> &str {
    if value.chars().any(char::is_whitespace) || crate::credentials::looks_secret(value) {
        "<redacted>"
    } else {
        value
    }
}

struct McpCommand {
    program: String,
    starts_server: bool,
}

fn config_file(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => ".mcp.json",
        Harness::Codex => ".codex/config.toml",
        Harness::OpenCode => "opencode.json",
    }
}

/// Only the program may vary with install's --binary. Never echo arguments.
fn command(harness: Harness, text: &str) -> Option<McpCommand> {
    let local = |entry: &Value, kind: &str| {
        matches!(entry.get("enabled"), None | Some(Value::Bool(true)))
            && matches!(entry.get("disabled"), None | Some(Value::Bool(false)))
            && entry.get("type").is_none_or(|v| v == kind)
            && entry.get("url").is_none()
    };
    match harness {
        Harness::Claude => {
            let v: Value = serde_json::from_str(text).ok()?;
            let entry = v.pointer("/mcpServers/mdkg")?;
            Some(McpCommand {
                program: entry.get("command")?.as_str()?.to_owned(),
                starts_server: local(entry, "stdio") && entry["args"] == serde_json::json!(["mcp"]),
            })
        }
        Harness::OpenCode => {
            let v: Value = serde_json::from_str(text).ok()?;
            let entry = v.pointer("/mcp/mdkg")?;
            let command = entry.get("command")?.as_array()?;
            Some(McpCommand {
                program: command.first()?.as_str()?.to_owned(),
                starts_server: local(entry, "local") && command.len() == 2 && command[1] == "mcp",
            })
        }
        Harness::Codex => {
            let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
            let entry = doc.get("mcp_servers")?.get("mdkg")?;
            let enabled = entry
                .get("enabled")
                .is_none_or(|v| v.as_bool() == Some(true))
                && entry
                    .get("disabled")
                    .is_none_or(|v| v.as_bool() == Some(false));
            let args = entry.get("args").and_then(|v| v.as_array());
            Some(McpCommand {
                program: entry.get("command")?.as_str()?.to_owned(),
                starts_server: enabled
                    && entry.get("url").is_none()
                    && args.is_some_and(|a| {
                        a.len() == 1 && a.get(0).and_then(|v| v.as_str()) == Some("mcp")
                    }),
            })
        }
    }
}

fn executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    file.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o100 != 0)
}

fn available(root: &Path, program: &str, path: Option<&OsStr>) -> bool {
    if program.contains('/') {
        executable(&root.join(program))
    } else {
        on_path(program, path).iter().any(|p| executable(p))
    }
}

pub(super) fn mcp_check(context: &CheckContext<'_>, path: Option<&OsStr>) -> Check {
    let root = context.projection_root;
    let projections = context.projections;
    let mut files = Vec::new();
    let mut problems = Vec::new();
    let mut hints = Vec::new();
    let mut refresh = Vec::new();
    for h in Harness::ALL.into_iter().filter(|h| projections.mcp(*h)) {
        let file = config_file(h);
        let server = std::fs::read_to_string(root.join(file))
            .ok()
            .and_then(|text| command(h, &text));
        if let Some(server) = server {
            let runnable = available(root, &server.program, path);
            if runnable && server.starts_server {
                files.push(file);
                continue;
            }
            if !runnable {
                problems.push(format!(
                    "{file} runs `{}`, which must resolve to a regular file executable by its owner",
                    shown_config_value(&server.program)
                ));
            }
            if !server.starts_server {
                problems.push(format!(
                    "{file} must enable the local mdkg server with the single argument `mcp`"
                ));
            }
        } else if projections.declared() {
            problems.push(format!(
                "mcp:{} is enabled, but {file} names no mdkg server",
                h.name()
            ));
        } else {
            // Before projections were declared, only check entries that exist.
            continue;
        }
        if let Some(note) = context.preservation_note(file) {
            hints.push(format!(
                "{note}. Manually configure the mdkg server in {file} to run `{BIN} mcp`"
            ));
        } else {
            refresh.push(file);
        }
    }
    if !problems.is_empty() {
        if !refresh.is_empty() {
            hints.push(format!(
                "Enable the local mdkg entries and run `{BIN} install` to refresh {}",
                refresh.join(", ")
            ));
        }
        return check("mcp", Status::Warning, problems.join("; ")).hint(hints.join(". "));
    }
    if files.is_empty() {
        if !Harness::ALL.into_iter().any(|h| projections.mcp(h)) {
            return check("mcp", Status::Skip, "no MCP projection is enabled").hint(format!(
                "`{BIN} install --enable mcp:claude,mcp:codex,mcp:opencode` writes them"
            ));
        }
        return check(
            "mcp",
            Status::Skip,
            "no agent MCP config names an mdkg server",
        )
        .hint(format!(
            "`{BIN} install` writes them for Claude Code, Codex and OpenCode"
        ));
    }
    check(
        "mcp",
        Status::Ok,
        format!("mdkg server found for {}", files.join(", ")),
    )
}
