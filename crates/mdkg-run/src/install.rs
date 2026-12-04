//! `mdkg install` (harness v0.1, M5): sets a project up so Claude
//! Code, Codex and OpenCode agents share the mdkg MCP server, one AGENTS.md
//! and the same skills.
//!
//! - MCP configs: `.mcp.json` (Claude), `.codex/config.toml` (Codex) and
//!   `opencode.json` (OpenCode), each gaining an `mdkg` server that runs
//!   `mdkg mcp`. Other servers and settings are kept.
//! - AGENTS.md only, never a new CLAUDE.md: Claude Code reads AGENTS.md
//!   natively since 2.1.277. The installer owns one marked block in it.
//! - Skills: each `.mdkg/skills/<name>/` is mirrored to `.agents/skills/`
//!   (Codex, OpenCode) and `.claude/skills/` (Claude), its SKILL.md
//!   projected into each harness's own keys and its files' exec bits kept
//!   only on declared scripts ([`skill_md`]). The mirrors are
//!   [`mdkg_session::install::mirrors`], which `mdkg skills sync` runs too.
//!
//! Every change is planned first and nothing is written unless every file
//! can be handled, so a refused file never leaves the others half done
//! ([`mdkg_session::install::apply`]), and each is recorded for `install
//! --undo` ([`mdkg_session::install::record`]). A second run changes
//! nothing.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::harness::Adapted as _;
use crate::profile::MCP_SERVER;
use mdkg_session::Harness;
use mdkg_session::error::RunError;
use mdkg_session::install::apply::{execute, lock_undo};
use mdkg_session::install::mirrors::{
    MANAGED_LIST, linked_skill_notes, managed_lists, managed_slugs, refuse_mirror_link, skills,
};
use mdkg_session::install::record::{CODE_UNDO_CHANGED, recorded_paths, undo_files};
use mdkg_session::install::{
    Action, CODE_CONFLICT, Change, InstallReport, Op, Planned, at, files_under, locate, plan_text,
    pretty, read_object, read_text, rel, same_file, skill_md, sync_dir, tree, unmergeable,
    write_atomically,
};
use mdkg_session::projection::{self, AGENTS_MD, Projections};
use mdkg_session::projection::{BLOCK_END, BLOCK_START, agents_block, block_span};

pub mod command;
pub(crate) mod held;
pub mod hook_files;
mod ignores;

/// The MCP server command each agent starts.
#[derive(Debug, Clone)]
pub struct Server<'a> {
    pub command: &'a str,
    pub args: &'a [&'a str],
    /// The actor the server starts as, set as `MDKG_ACTOR` in the entry's
    /// environment (`install --mcp-actor`); `None` leaves the entry's
    /// environment as it is.
    pub actor: Option<&'a str>,
}

pub const DEFAULT_SERVER: Server<'static> = Server {
    command: "mdkg",
    args: &["mcp"],
    actor: None,
};

/// The markers of the block mdkg v0.1's installer kept, replaced in
/// place by the current block.
const LEGACY_START: &str = "<!-- mdkg:harness:start -->";

const LEGACY_END: &str = "<!-- mdkg:harness:end -->";

/// A remote `mdkg` server entry install won't touch: the message names it
/// and the fix.
fn remote_entry(root: &Path, path: &Path, section: &str) -> RunError {
    unmergeable(
        root,
        path,
        &format!("has a remote server at {section}.{MCP_SERVER} (a url or http type)"),
    )
    .with_hint(format!(
        "rename that entry (or remove it) so install can add the local {MCP_SERVER} server, then run install again"
    ))
}

/// Merges `fields` into `obj[section][MCP_SERVER]`: only those keys are
/// set, so the user's other keys on the entry (an `env`, `enabled: false`)
/// and everything else in the file are kept (orchestrator, 2026-10-21).
/// `defaults` are set only where the entry lacks them. `actor`, when
/// given, is `(the entry's environment key, the actor)`: `MDKG_ACTOR` is
/// set there and the user's other variables are kept.
fn merge_server(
    root: &Path,
    path: &Path,
    mut obj: Map<String, Value>,
    section: &str,
    fields: Map<String, Value>,
    defaults: Map<String, Value>,
    actor: Option<(&str, &str)>,
) -> Result<Value, RunError> {
    let servers = obj
        .entry(section)
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(servers) = servers else {
        return Err(unmergeable(
            root,
            path,
            &format!("has a `{section}` that isn't an object"),
        ));
    };
    let entry = servers
        .entry(MCP_SERVER)
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(entry) = entry else {
        return Err(unmergeable(
            root,
            path,
            "has an mdkg server entry that isn't an object",
        ));
    };
    // A remote server (http, sse, OpenCode's "remote", or one with a url)
    // isn't the local one install sets up; merging a command into it would
    // leave a mixed entry (orchestrator, 2026-10-21).
    let remote = entry.contains_key("url")
        || entry
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| matches!(t, "http" | "sse" | "remote" | "streamable-http"));
    if remote {
        return Err(remote_entry(root, path, section));
    }
    for (k, v) in defaults {
        entry.entry(k).or_insert(v);
    }
    entry.extend(fields);
    if let Some((key, actor)) = actor {
        let Value::Object(env) = entry
            .entry(key)
            .or_insert_with(|| Value::Object(Map::new()))
        else {
            return Err(unmergeable(
                root,
                path,
                &format!("has an mdkg server `{key}` that isn't an object"),
            ));
        };
        env.insert(mdkg_ops::caller::ACTOR_ENV.into(), json!(actor));
    }
    Ok(Value::Object(obj))
}

fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

pub(crate) fn claude_mcp(root: &Path, server: &Server<'_>) -> Result<Planned, RunError> {
    let path = root.join(".mcp.json");
    let (old, obj, at) = read_object(root, &path)?;
    let fields = object(json!({"command": server.command, "args": server.args}));
    let actor = server.actor.map(|a| ("env", a));
    let merged = merge_server(root, &path, obj, "mcpServers", fields, Map::new(), actor)?;
    Ok(plan_text(path, at, old.as_deref(), pretty(&merged)))
}

/// The `$schema` install gives an opencode.json that has none.
const OPENCODE_SCHEMA: &str = "https://opencode.ai/config.json";

pub(crate) fn opencode_mcp(root: &Path, server: &Server<'_>) -> Result<Planned, RunError> {
    let path = root.join("opencode.json");
    let (old, mut obj, at) = read_object(root, &path)?;
    obj.entry("$schema")
        .or_insert_with(|| json!(OPENCODE_SCHEMA));
    let mut command = vec![server.command.to_string()];
    command.extend(server.args.iter().map(|a| a.to_string()));
    let fields = object(json!({"command": command}));
    let defaults = object(json!({"type": "local", "enabled": true}));
    let actor = server.actor.map(|a| ("environment", a));
    let merged = merge_server(root, &path, obj, "mcp", fields, defaults, actor)?;
    Ok(plan_text(path, at, old.as_deref(), pretty(&merged)))
}

/// Sets `mcp_servers.mdkg.command` and `args` in `.codex/config.toml`, in
/// place: `toml_edit` keeps comments, layout, the user's other keys on the
/// entry and its sub-tables (an `env`), and every other table (the maintainer,
/// 2026-10-21). A file that doesn't parse, or whose `mcp_servers` or `mdkg`
/// isn't a table, is refused.
pub(crate) fn codex_mcp(root: &Path, server: &Server<'_>) -> Result<Planned, RunError> {
    use toml_edit::{Array, DocumentMut, Item, Table, value};
    let path = root.join(".codex").join("config.toml");
    let (old, at) = read_text(root, &path)?;
    let text = old.clone().unwrap_or_default();
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|_| unmergeable(root, &path, "isn't valid TOML"))?;
    let servers = doc.entry("mcp_servers").or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true);
        Item::Table(t)
    });
    let servers = servers
        .as_table_like_mut()
        .ok_or_else(|| unmergeable(root, &path, "has an `mcp_servers` that isn't a table"))?;
    let created = !servers.contains_key(MCP_SERVER);
    let entry = servers
        .entry(MCP_SERVER)
        .or_insert(Item::Table(Table::new()));
    let entry = entry
        .as_table_like_mut()
        .ok_or_else(|| unmergeable(root, &path, "has an mdkg server that isn't a table"))?;
    if entry.contains_key("url") {
        return Err(remote_entry(root, &path, "mcp_servers"));
    }
    let current_args: Option<Vec<&str>> = entry
        .get("args")
        .and_then(Item::as_array)
        .map(|a| a.iter().filter_map(toml_edit::Value::as_str).collect());
    // Without an actor to set, the entry's `env` is the user's, whatever it is.
    let actor_set = server.actor.is_none_or(|actor| {
        entry
            .get("env")
            .and_then(Item::as_table_like)
            .and_then(|t| t.get(mdkg_ops::caller::ACTOR_ENV))
            .and_then(Item::as_str)
            == Some(actor)
    });
    let already = entry.get("command").and_then(Item::as_str) == Some(server.command)
        && current_args.as_deref() == Some(server.args)
        && entry
            .get("args")
            .and_then(Item::as_array)
            .is_some_and(|a| a.len() == server.args.len())
        && actor_set;
    if already {
        // Nothing to change: the file stays byte for byte.
        return Ok(plan_text(path, at, old.as_deref(), text));
    }
    let mut args = Array::new();
    for a in server.args {
        args.push(*a);
    }
    // A replaced value keeps its decoration (the spacing after `=` and a
    // trailing comment).
    let set = |slot: &mut toml_edit::Value, new: toml_edit::Value| {
        let decor = slot.decor().clone();
        *slot = new;
        *slot.decor_mut() = decor;
    };
    match entry.get_mut("command").and_then(Item::as_value_mut) {
        Some(v) => set(v, server.command.into()),
        None => {
            entry.insert("command", value(server.command));
        }
    }
    match entry.get_mut("args").and_then(Item::as_value_mut) {
        Some(v) => set(v, toml_edit::Value::Array(args)),
        None => {
            entry.insert("args", value(args));
        }
    }
    // The actor goes in `env`, inline or a sub-table as the file has it;
    // the user's other variables are kept.
    if let Some(actor) = server.actor
        && !actor_set
    {
        let env = entry
            .entry("env")
            .or_insert(value(toml_edit::InlineTable::new()))
            .as_table_like_mut()
            .ok_or_else(|| {
                unmergeable(root, &path, "has an mdkg server `env` that isn't a table")
            })?;
        match env
            .get_mut(mdkg_ops::caller::ACTOR_ENV)
            .and_then(Item::as_value_mut)
        {
            Some(v) => set(v, actor.into()),
            None => {
                env.insert(mdkg_ops::caller::ACTOR_ENV, value(actor));
            }
        }
    }
    // A new table goes at the end of the file, after every other table (left
    // to itself, toml_edit puts it right after `mcp_servers`); comments that
    // ended the file belong to what came before, so they stay above it.
    if created {
        let last = last_position(doc.as_table());
        if let Some(t) = doc
            .get_mut("mcp_servers")
            .and_then(|m| m.get_mut(MCP_SERVER))
            .and_then(Item::as_table_mut)
        {
            t.set_position(Some(last + 1));
        }
        let trailing = doc.trailing().as_str().unwrap_or_default().to_string();
        // Only a [mcp_servers.mdkg] header prints a prefix: inside an inline
        // `mcp_servers = {…}` the comment would be lost.
        if !trailing.trim().is_empty()
            && doc.get("mcp_servers").is_some_and(Item::is_table)
            && let Some(t) = doc
                .get_mut("mcp_servers")
                .and_then(|m| m.get_mut(MCP_SERVER))
                .and_then(Item::as_table_mut)
        {
            t.decor_mut().set_prefix(format!("{trailing}\n"));
            doc.set_trailing("");
        }
    }
    let mut new = doc.to_string();
    // New lines come out with LF; a CRLF file stays CRLF throughout.
    if text.contains("\r\n") {
        new = new.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    Ok(plan_text(path, at, old.as_deref(), new))
}

/// The highest position of any table in the document.
fn last_position(t: &toml_edit::Table) -> isize {
    use toml_edit::Item;
    let mut last = t.position().unwrap_or(0);
    for (_, item) in t.iter() {
        match item {
            Item::Table(sub) => last = last.max(last_position(sub)),
            Item::ArrayOfTables(a) => {
                for sub in a.iter() {
                    last = last.max(last_position(sub));
                }
            }
            _ => {}
        }
    }
    last
}

/// Keeps the installer's block in AGENTS.md current, leaving the rest of the
/// file alone: the current block replaced, or v0.1's `mdkg:harness` one in
/// its place, or the block added at the end.
/// The heading of an AGENTS.md install creates.
const NEW_AGENTS_HEADING: &str = "# Agent guide";

/// An AGENTS.md mdkg can't take its block out of or put it into.
fn broken_agents(root: &Path, path: &Path) -> RunError {
    unmergeable(
        root,
        path,
        "has a broken, doubled or overlapping mdkg:instructions (or v0.1 mdkg:harness) block",
    )
}

/// Where AGENTS.md's mdkg block (current) and v0.1's (legacy) are, each
/// with the line break after its end marker. Each marker family once,
/// start before end, or not at all, and the two apart; anything else is
/// refused rather than guessed at (review of b9efa46), by install and by
/// disable alike (review of 6af00f9).
fn agents_spans(text: &str) -> Result<AgentsSpans, ()> {
    let current = block_span(text, BLOCK_START, BLOCK_END)?;
    let legacy = block_span(text, LEGACY_START, LEGACY_END)?;
    if let (Some((s, e)), Some((ls, le))) = (current, legacy)
        && s < le
        && ls < e
    {
        return Err(());
    }
    Ok((current, legacy))
}

/// AGENTS.md's (current, legacy) block spans.
type AgentsSpans = (Option<(usize, usize)>, Option<(usize, usize)>);

fn agents_md(root: &Path, command: &str) -> Result<Planned, RunError> {
    let path = root.join("AGENTS.md");
    let block = agents_block(command);
    let (old, at) = read_text(root, &path)?;
    let text = old.clone().unwrap_or_default();
    // Keep the file's line endings.
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let block = block.replace('\n', eol);
    let (current, legacy) = agents_spans(&text).map_err(|()| broken_agents(root, &path))?;
    let new = match (current, legacy) {
        // The current block in its place; v0.1's, if it's still there too,
        // goes.
        (Some((s, e)), Some((ls, le))) => {
            let mut t = text.clone();
            let (first, second) = if s < ls {
                ((s, e, block.as_str()), (ls, le, ""))
            } else {
                ((ls, le, ""), (s, e, block.as_str()))
            };
            t.replace_range(second.0..second.1, second.2);
            t.replace_range(first.0..first.1, first.2);
            t
        }
        (Some((s, e)), None) | (None, Some((s, e))) => {
            format!("{}{block}{}", &text[..s], &text[e..])
        }
        (None, None) if text.trim().is_empty() => format!("{NEW_AGENTS_HEADING}{eol}{eol}{block}"),
        (None, None) => format!("{}{eol}{eol}{block}", text.trim_end()),
    };
    Ok(plan_text(path, at, old.as_deref(), new))
}

/// Every change install would make, the config files first.
#[cfg(test)]
fn planned(root: &Path, server: &Server<'_>) -> Result<Vec<Planned>, RunError> {
    let projections = Projections::read(root)?;
    planned_noting(root, root, server, &projections, &mut Vec::new(), &[]).map(|(plan, _)| plan)
}

/// [`planned`] for the enabled projections, with notes on the skills it
/// skips, and how many config files lead the plan (each listed in the
/// report even when unchanged).
fn planned_noting(
    source: &Path,
    root: &Path,
    server: &Server<'_>,
    projections: &Projections,
    notes: &mut Vec<String>,
    pending_hooks: &[(Harness, String)],
) -> Result<(Vec<Planned>, usize), RunError> {
    let mut plan = Vec::new();
    for h in Harness::ALL {
        if projections.mcp(h) {
            plan.push(h.adapter().mcp_project(root, server)?);
        }
    }
    if projections.agents_md() {
        plan.push(agents_md(root, server.command)?);
    }
    let configs = plan.len();
    for h in Harness::ALL {
        if projections.hooks(h) {
            if let Some((_, canonical)) = pending_hooks.iter().find(|(pending, _)| *pending == h) {
                plan.extend(hook_files::plans_from_canonical(
                    source, root, h, canonical,
                )?);
            } else {
                plan.extend(hook_plans(source, root, server.command, h)?);
            }
        }
    }
    let mirrors = projections.mirrors();
    // Includes are filled from the same graph the skills come from.
    let mut graph = skill_md::Graph::at(source);
    // Install's source is this repository's: its checkout, or in ref mode
    // its graph cache.
    plan.extend(skills(
        source,
        root,
        notes,
        &mirrors,
        &mut graph,
        skill_md::Origin::Own,
    )?);
    managed_lists(source, root, &mut plan, &mirrors)?;
    Ok((plan, configs))
}

/// What syncing the hooks of `harness` writes, from their canonical
/// file under `.mdkg/hooks/`, with `bin` the binary the MCP entries run.
fn hook_plans(
    source: &Path,
    root: &Path,
    bin: &str,
    harness: Harness,
) -> Result<Vec<Planned>, RunError> {
    hook_files::plans(source, root, bin, harness)
}

/// What disabling the hooks of `harness` removes.
fn hook_removals(source: &Path, root: &Path, harness: Harness) -> Result<Vec<Planned>, RunError> {
    hook_files::removals(source, root, harness)
}

/// What disabling a projection removes: mdkg's part of its files. Another
/// MCP server, the rest of AGENTS.md and the user's own skills stay; a file
/// left with nothing but what mdkg put there goes.
fn removals(source: &Path, root: &Path, name: &str) -> Result<Vec<Planned>, RunError> {
    let gone = |path: PathBuf| -> Result<Planned, RunError> {
        Ok(Planned {
            at: locate(root, &path, false)?,
            path,
            action: Action::Removed,
            op: Op::Remove,
        })
    };
    let json_without =
        |rel: &str, section: &str, schema: Option<&str>| -> Result<Vec<Planned>, RunError> {
            let path = root.join(rel);
            let (old, mut obj, at) = read_object(root, &path)?;
            let Some(old) = old else {
                return Ok(Vec::new());
            };
            let Some(servers) = obj.get_mut(section).and_then(Value::as_object_mut) else {
                return Ok(Vec::new());
            };
            if servers.remove(MCP_SERVER).is_none() {
                return Ok(Vec::new());
            }
            if servers.is_empty() {
                obj.remove(section);
            }
            // The `$schema` install adds to opencode.json, not one of the
            // user's own (review of 6af00f9).
            if obj.is_empty()
                || (schema.is_some()
                    && obj.len() == 1
                    && obj.get("$schema") == Some(&json!(schema.expect("present above"))))
            {
                return Ok(vec![gone(path)?]);
            }
            Ok(vec![plan_text(
                path,
                at,
                Some(&old),
                pretty(&Value::Object(obj)),
            )])
        };
    if let Some(h) = name.strip_prefix("mcp:").and_then(Harness::parse) {
        let mcp = h.adapter().mcp_projection();
        return match mcp.format {
            crate::harness::McpFormat::Json { .. } => {
                json_without(mcp.path, mcp.section, mcp.schema)
            }
            crate::harness::McpFormat::Toml => {
                let path = root.join(mcp.path);
                let (old, at) = read_text(root, &path)?;
                let Some(old) = old else {
                    return Ok(Vec::new());
                };
                let mut doc = old
                    .parse::<toml_edit::DocumentMut>()
                    .map_err(|e| unmergeable(root, &path, &format!("isn't TOML: {e}")))?;
                let Some(servers) = doc.get_mut(mcp.section).and_then(|t| t.as_table_like_mut())
                else {
                    return Ok(Vec::new());
                };
                if servers.remove(MCP_SERVER).is_none() {
                    return Ok(Vec::new());
                }
                if servers.is_empty() {
                    doc.remove(mcp.section);
                }
                let text = doc.to_string();
                if text.trim().is_empty() {
                    return Ok(vec![gone(path)?]);
                }
                Ok(vec![plan_text(path, at, Some(&old), text)])
            }
        };
    }
    match name {
        AGENTS_MD => {
            let path = root.join("AGENTS.md");
            let (old, at) = read_text(root, &path)?;
            let Some(old) = old else {
                return Ok(Vec::new());
            };
            // Both blocks, v0.1's too, checked as install checks them.
            let (current, legacy) = agents_spans(&old).map_err(|()| broken_agents(root, &path))?;
            let mut spans: Vec<(usize, usize)> = [current, legacy].into_iter().flatten().collect();
            if spans.is_empty() {
                return Ok(Vec::new());
            }
            spans.sort_unstable();
            let nl = if old.contains("\r\n") { "\r\n" } else { "\n" };
            // From the last, so the first's offsets still hold; each takes
            // the blank line install put before it.
            let mut text = old.clone();
            for (start, end) in spans.into_iter().rev() {
                let before = text[..start].trim_end_matches(['\n', '\r']);
                let after = &text[end..];
                text = match (before.is_empty(), after.trim().is_empty()) {
                    (true, _) => after.to_string(),
                    (false, true) => format!("{before}{nl}"),
                    (false, false) => {
                        format!("{before}{nl}{nl}{}", after.trim_start_matches(['\n', '\r']))
                    }
                };
            }
            // Nothing left but the heading install gives a new file.
            if matches!(text.trim(), "" | NEW_AGENTS_HEADING) {
                return Ok(vec![gone(path)?]);
            }
            Ok(vec![plan_text(path, at, Some(&old), text)])
        }
        hook if hook.starts_with("hooks:") => {
            let h = Harness::ALL
                .into_iter()
                .find(|h| hook == format!("hooks:{}", h.name()));
            h.map_or(Ok(Vec::new()), |h| hook_removals(source, root, h))
        }
        mirror if mirror.starts_with("skills:") => {
            let dir = root.join(&mirror["skills:".len()..]);
            let list = dir.join(MANAGED_LIST);
            refuse_mirror_link(root, &list)?;
            let (old, _) = read_text(root, &list)?;
            let Some(old) = old else {
                return Ok(Vec::new());
            };
            let mut plan = Vec::new();
            for slug in managed_slugs(&old) {
                let to = dir.join(&slug);
                refuse_mirror_link(root, &to)?;
                if !fs::symlink_metadata(&to).is_ok_and(|m| m.is_dir()) {
                    continue;
                }
                for f in files_under(&to, false) {
                    plan.push(gone(to.join(&f))?);
                }
            }
            plan.push(gone(list)?);
            Ok(plan)
        }
        _ => Ok(Vec::new()),
    }
}

/// Sets the project at `root` up for the harness. Everything is planned
/// before anything is written, so a file that can't be merged refuses the
/// whole install. With `dry_run`, reports what would change and writes
/// nothing.
pub fn install(
    root: &Path,
    server: &Server<'_>,
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    install_changing(root, server, &[], &[], dry_run, undo_dir)
}

/// [`install`] after adding `enable` to the projections `.mdkg/config.json`
/// lists and taking `disable` out, with mdkg's part of each disabled one
/// removed. The config's new list is one more change of the same plan, so
/// a dry run shows it and `--undo` puts it back.
pub fn install_changing(
    root: &Path,
    server: &Server<'_>,
    enable: &[&'static str],
    disable: &[&'static str],
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    install_changing_from(root, root, server, enable, disable, None, dry_run, undo_dir)
}

/// [`install_changing`] reading the graph's side (its config, skills and
/// the hooks' canonical files) from `source` and writing the projections
/// in `root`. In checkout mode both are the checkout; in ref mode `source`
/// is the graph cache. With `hooks`, the hook projections are opt-in
/// ([`opted_in`]): `Some(true)` is `--hooks`.
#[allow(clippy::too_many_arguments)]
pub fn install_changing_from(
    source: &Path,
    root: &Path,
    server: &Server<'_>,
    enable: &[&'static str],
    disable: &[&'static str],
    hooks: Option<bool>,
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    let gate = |p: Projections| match hooks {
        None => (p, Vec::new()),
        Some(asked) => opted_in(source, root, undo_dir, &p, asked, enable),
    };
    let noted = |r: Result<InstallReport, RunError>, skipped: Vec<&str>| {
        r.map(|mut r| {
            if !skipped.is_empty() {
                r.notes.push(skipped_note(&skipped));
            }
            r
        })
    };
    if let Some(both) = enable.iter().find(|n| disable.contains(n)) {
        return Err(RunError::usage(
            projection::CODE_CONFIG,
            format!("{both} is both enabled and disabled"),
        ));
    }
    let _held = lock_undo(undo_dir)?;
    if enable.is_empty() && disable.is_empty() {
        let (projections, skipped) = gate(Projections::read(source)?);
        return noted(
            sync(
                source,
                root,
                server,
                &projections,
                &[],
                None,
                dry_run,
                undo_dir,
            ),
            skipped,
        );
    }
    // The cache is never written: in ref mode the list changes by a
    // publish to the graph ref, then a sync ([`install_listed`]).
    if source != root {
        return Err(RunError::usage(
            projection::CODE_CONFIG,
            "the projection list changes on the graph ref, not in the graph cache",
        ));
    }
    let path = source.join(".mdkg").join("config.json");
    let (text, at) = read_text(source, &path)?;
    let not_object = || {
        RunError::usage(
            projection::CODE_CONFIG,
            ".mdkg/config.json isn't a JSON object",
        )
    };
    let text = text.ok_or_else(not_object)?;
    let parsed: Value = serde_json::from_str(&text).map_err(|_| not_object())?;
    let next = Projections::from_config(&parsed)?.with(enable, disable);
    let new = projection::set_in_config(&text, &next.names()).ok_or_else(not_object)?;
    let config = plan_text(path, at, Some(&text), new);
    let (next, skipped) = gate(next);
    noted(
        sync(
            source,
            root,
            server,
            &next,
            disable,
            Some(config),
            dry_run,
            undo_dir,
        ),
        skipped,
    )
}

/// What install says about hook projections it skipped (G24).
pub fn skipped_note(skipped: &[&str]) -> String {
    format!(
        "{} listed but not installed here: hooks are opt-in; `{} install --hooks` installs them",
        skipped.join(", "),
        mdkg_format::program::BIN.as_str()
    )
}

/// Hooks are opt-in (G24, dec-01a188da; orchestrator #12837, Q5): of the
/// hook projections `listed` names (`hooks:git`, `hooks:claude`,
/// `hooks:codex`, `hooks:opencode`), install syncs one only when `asked`
/// (`--hooks`), when `enabling` names it, or when it's already installed
/// in this checkout (by this checkout's install, as `undo_dir` records,
/// or `hooks:git`'s own record). Returns the projections to sync and the
/// hook projections skipped.
pub fn opted_in(
    source: &Path,
    root: &Path,
    undo_dir: Option<&Path>,
    listed: &Projections,
    asked: bool,
    enabling: &[&str],
) -> (Projections, Vec<&'static str>) {
    let written: Vec<String> = undo_dir
        .map(|d| recorded_paths(root, d))
        .unwrap_or_default();
    let off = undo_dir.map(hooks_off).unwrap_or_default();
    let here = |name: &str| {
        if name == projection::GIT_HOOKS {
            // Disabled here since, it's off (#14242).
            return !off.iter().any(|o| o == name) && hook_files::git_installed_here(root);
        }
        Harness::ALL
            .into_iter()
            .find(|h| name == format!("hooks:{}", h.name()))
            .is_some_and(|h| {
                let target = h.adapter().hook_layout().target;
                // A record of the target is an install here, unless the
                // hooks were disabled here since (#13893): that's recorded,
                // so a record kept after a disable is no opt-in, while a
                // file that merely drifted still syncs.
                // An install from before dec-01a18ee0 item 11 recorded
                // Claude's hooks at the shared file: still installed here
                // while mdkg's entries are still in it (#13434). The
                // canonical entries are `source`'s: in ref mode, the
                // graph cache's (#13893).
                let current = written.iter().any(|w| w == target) && !off.iter().any(|o| o == name);
                // Disabled here since, it's off whichever file held it (#14098).
                let legacy = h == Harness::Claude
                    && !off.iter().any(|o| o == name)
                    && written
                        .iter()
                        .any(|w| w == hook_files::LEGACY_CLAUDE_TARGET)
                    && hook_files::legacy_claude_hooks(source, root);
                current || legacy
            })
    };
    let skipped: Vec<&'static str> = listed
        .names()
        .into_iter()
        .filter(|n| n.starts_with("hooks:"))
        .filter(|n| !asked && !enabling.contains(n) && !here(n))
        .collect();
    (listed.with(&[], &skipped), skipped)
}

/// The hook files a sync of `projections` writes in the checkout that
/// install ignores (G24), as repository-relative paths: each harness
/// hook's projection (the canonical files under `.mdkg/hooks/` are the
/// graph's own), except a harness's own per-user file, which needs no
/// rule (Claude's `.claude/settings.local.json`, dec-01a18ee0 item 11).
/// `hooks:git` writes none there.
pub fn hook_targets(projections: &Projections) -> Vec<&'static str> {
    Harness::ALL
        .into_iter()
        .filter(|h| projections.hooks(*h))
        .map(|h| h.adapter().hook_layout())
        .filter(|l| !l.personal)
        .map(|l| l.target)
        .collect()
}

/// The hook projections disabled in this checkout since install last
/// synced them, in the undo folder: their records are no opt-in.
const HOOKS_OFF: &str = "hooks-off.json";

fn hooks_off(dir: &Path) -> Vec<String> {
    fs::read(dir.join(HOOKS_OFF))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Each hook projection in `disabled` is off here, recorded before the
/// sync removes it, and each one `projections` synced is on again,
/// recorded after the sync wrote it (`after`). So an interrupted sync
/// never leaves a disabled hook looking opted in, which a later install
/// would recreate; at worst one is marked off early, and running the
/// interrupted command again finishes it (#14098).
fn record_hooks_off(
    root: &Path,
    dir: &Path,
    projections: &Projections,
    disabled: &[&str],
    after: bool,
    git_written: bool,
) -> Result<(), RunError> {
    let mut off = hooks_off(dir);
    let before = off.clone();
    if after {
        // Each hook on again as soon as it's written: Git's only once its
        // own install succeeded (#14344).
        let git_on = git_written && projections.git_hooks();
        off.retain(|o| {
            let on = (git_on && o == projection::GIT_HOOKS)
                || Harness::ALL
                    .into_iter()
                    .any(|h| projections.hooks(h) && *o == format!("hooks:{}", h.name()));
            !on
        });
    } else {
        for d in disabled.iter().filter(|d| d.starts_with("hooks:")) {
            if !off.iter().any(|o| o == d) {
                off.push((*d).to_string());
            }
        }
    }
    let marker = dir.join(HOOKS_OFF);
    if off == before {
        // A retry: the marker there already is made durable too (#14344).
        if !after && !off.is_empty() && marker.is_file() {
            sync_dir(root, dir)?;
        }
        return Ok(());
    }
    let fresh = !dir.exists();
    let bytes = serde_json::to_vec(&off).unwrap_or_default();
    write_atomically(root, &marker, &bytes)?;
    // The rename made durable before any hook is removed, and a folder
    // made for it in its parent (#14242, #14344).
    sync_dir(root, dir)?;
    if fresh && let Some(parent) = dir.parent() {
        sync_dir(root, parent)?;
    }
    Ok(())
}

/// Each hook projection of `disabled` marked off in `undo_dir` now, before
/// a ref-mode install publishes the list without it (#14242).
pub fn mark_hooks_off(root: &Path, undo_dir: &Path, disabled: &[&str]) -> Result<(), RunError> {
    record_hooks_off(root, undo_dir, &Projections::none(), disabled, false, false)
}

/// The per-user hook files a sync of `projections` writes (Claude's
/// `.claude/settings.local.json`): one install creates goes in the clone's
/// own `info/exclude`, never a shared file, and one it finds keeps its
/// ignore state (dec-01a18ee0 item 11, orchestrator #13444).
pub fn personal_hook_targets(projections: &Projections) -> Vec<&'static str> {
    Harness::ALL
        .into_iter()
        .filter(|h| projections.hooks(*h))
        .map(|h| h.adapter().hook_layout())
        .filter(|l| l.personal)
        .map(|l| l.target)
        .collect()
}

/// Ref mode's sync (edd-01a18867, Config, "Install, the three setups"):
/// the graph's side read from `source` (the graph cache), the projections
/// written in `root`, for `projections` as given (the graph tip's list,
/// with any change already published), removing mdkg's part of each one
/// in `disabled` first. A planned path `keep` refuses is left alone, with
/// a note: the professional setup writes only files the repository
/// doesn't track.
#[allow(clippy::too_many_arguments)]
pub fn install_listed(
    source: &Path,
    root: &Path,
    server: &Server<'_>,
    projections: &Projections,
    disabled: &[&str],
    keep: &dyn Fn(&Path) -> bool,
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    let _held = lock_undo(undo_dir)?;
    sync_kept(
        source,
        root,
        server,
        projections,
        disabled,
        None,
        keep,
        dry_run,
        undo_dir,
        &[],
    )
}

/// Preview the complete post-publication projection plan using pending
/// canonical hook bytes in memory. The ordinary planner parses every
/// target, applies keep(), and checks all landings together; nothing is
/// written to the graph cache or projection files.
#[allow(clippy::too_many_arguments)]
pub fn preview_listed_with_hooks(
    source: &Path,
    root: &Path,
    server: &Server<'_>,
    projections: &Projections,
    disabled: &[&str],
    keep: &dyn Fn(&Path) -> bool,
    pending_hooks: &[(Harness, String)],
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    // This future-plan preview reads and validates only. In particular,
    // a fresh linked checkout's dry run must not create an install lock.
    // The real install_listed still serializes its undo-record writes.
    sync_kept(
        source,
        root,
        server,
        projections,
        disabled,
        None,
        keep,
        true,
        undo_dir,
        pending_hooks,
    )
}

/// [`install`] for `projections`, removing mdkg's part of each one in
/// `disabled` first.
#[cfg(test)]
fn install_with(
    root: &Path,
    server: &Server<'_>,
    projections: &Projections,
    disabled: &[&str],
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    let _held = lock_undo(undo_dir)?;
    sync(
        root,
        root,
        server,
        projections,
        disabled,
        None,
        dry_run,
        undo_dir,
    )
}

/// Writes exactly the projections enabled, after `config` (the config's
/// new list, if it changes) and the removal of mdkg's part of each one in
/// `disabled`. The caller holds the undo lock. The graph's side is read
/// from `source` (see [`install_changing_from`]).
#[allow(clippy::too_many_arguments)]
fn sync(
    source: &Path,
    root: &Path,
    server: &Server<'_>,
    projections: &Projections,
    disabled: &[&str],
    config: Option<Planned>,
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    sync_kept(
        source,
        root,
        server,
        projections,
        disabled,
        config,
        &|_| true,
        dry_run,
        undo_dir,
        &[],
    )
}

/// Where the setup guide is. In checkout mode it's the checkout's own
/// file; in ref mode (`source` is the graph cache) it's on the graph ref,
/// and no checkout has it.
fn readme_note(source: &Path, root: &Path) -> String {
    const WHAT: &str = "for projection choices, skill sync and starting agents.";
    if source == root {
        return format!("See .mdkg/README.md {WHAT}");
    }
    // Ref mode: install itself refreshes the skill mirrors.
    const WHAT_REF: &str = "for projection choices and starting agents.";
    let name = mdkg_graph::graphref::resolve(root)
        .ok()
        .flatten()
        .map_or_else(|| mdkg_api::setup::GRAPH.to_owned(), |g| g.name);
    let show = mdkg_format::shell::shell_word(&format!("{name}:.mdkg/README.md"));
    format!("See the graph's .mdkg/README.md (`git show {show}`) {WHAT_REF}")
}

/// [`sync`], leaving alone each planned path `keep` refuses.
#[allow(clippy::too_many_arguments)]
fn sync_kept(
    source: &Path,
    root: &Path,
    server: &Server<'_>,
    projections: &Projections,
    disabled: &[&str],
    config: Option<Planned>,
    keep: &dyn Fn(&Path) -> bool,
    dry_run: bool,
    undo_dir: Option<&Path>,
    pending_hooks: &[(Harness, String)],
) -> Result<InstallReport, RunError> {
    let mut skill_notes = Vec::new();
    let mut plan: Vec<Planned> = config.into_iter().collect();
    for name in disabled {
        plan.extend(removals(source, root, name)?);
    }
    let mut left: Vec<String> = Vec::new();
    plan.retain(|p| {
        let kept = keep(&p.path);
        if !kept {
            left.push(rel(root, &p.path));
        }
        kept
    });
    let first = plan.len();
    let (mut enabled, mut configs) = planned_noting(
        source,
        root,
        server,
        projections,
        &mut skill_notes,
        pending_hooks,
    )?;
    // The config files lead the plan: count the ones left alone among
    // them, by their place before any was dropped.
    let leading = configs;
    let mut index = 0;
    enabled.retain(|p| {
        let kept = keep(&p.path);
        if !kept {
            left.push(rel(root, &p.path));
            if index < leading {
                configs -= 1;
            }
        }
        index += 1;
        kept
    });
    if !left.is_empty() {
        skill_notes.push(format!(
            "left alone, since the repository tracks them: {}",
            left.join(", ")
        ));
    }
    refuse_shared_removals(root, &plan, &enabled)?;
    plan.append(&mut enabled);
    if projections.git_hooks() {
        let names: std::collections::BTreeSet<_> = projections
            .names()
            .into_iter()
            .chain(disabled.iter().copied())
            .collect();
        let mut destinations: Vec<PathBuf> = names
            .iter()
            .filter_map(|n| n.strip_prefix("skills:"))
            .map(|n| root.join(n))
            .collect();
        if names.contains(projection::AGENTS_MD) {
            destinations.push(root.join("AGENTS.md"));
        }
        for h in Harness::ALL {
            if names.contains(format!("mcp:{}", h.name()).as_str()) {
                destinations.push(root.join(h.adapter().mcp_projection().path));
            }
            if names.contains(format!("hooks:{}", h.name()).as_str()) {
                destinations.push(root.join(h.adapter().hook_layout().target));
            }
        }
        hook_files::git_projection_preflight(root, &destinations)?;
    }
    if !dry_run && let Some(dir) = undo_dir {
        record_hooks_off(root, dir, projections, disabled, false, false)?;
    }
    execute(root, &plan, dry_run, undo_dir)?;
    // On again once written: the harnesses' hooks now, so a Git hook that
    // then fails doesn't leave them marked off (#14344); Git's after.
    if !dry_run && let Some(dir) = undo_dir {
        record_hooks_off(root, dir, projections, disabled, true, false)?;
    }
    let git_note = git_hooks(root, server, projections, disabled, dry_run)?;
    if !dry_run && let Some(dir) = undo_dir {
        record_hooks_off(root, dir, projections, disabled, true, true)?;
    }
    let changes = plan
        .iter()
        .enumerate()
        // The enabled config files are always listed; skill files only when
        // they change.
        .filter(|(i, p)| (*i >= first && *i < first + configs) || p.action != Action::Unchanged)
        .map(|(_, p)| Change {
            path: rel(root, &p.path),
            action: p.action,
        })
        .collect();
    let mut notes: Vec<String> = git_note.into_iter().collect();
    if fs::symlink_metadata(source.join(".mdkg/README.md")).is_ok_and(|m| m.is_file()) {
        notes.push(readme_note(source, root));
    }
    if projections.mcp(Harness::Codex) {
        notes.push(
            "Codex reads .codex/config.toml only in a trusted project: trust it once in Codex."
                .to_string(),
        );
    }
    notes.extend(linked_skill_notes(source));
    notes.extend(skill_notes);
    if (projections.hooks(Harness::Claude) || disabled.contains(&"hooks:claude"))
        && hook_files::legacy_claude_hooks(source, root)
    {
        notes.push(format!(
            "{} still holds mdkg's hooks from an earlier install; they're in {} now, and \
             install never edits the shared file, so take them out of it by hand, or Claude \
             runs both",
            hook_files::LEGACY_CLAUDE_TARGET,
            Harness::Claude.adapter().hook_layout().target
        ));
    }
    let claude_md = root.join("CLAUDE.md");
    if same_file(&root.join("AGENTS.md"), &claude_md) {
        notes.push(
            "AGENTS.md and CLAUDE.md are one file through a link; keep both, or the other \
             name goes stale."
                .to_string(),
        );
    } else if claude_md.exists() {
        notes.push(
            "CLAUDE.md exists; Claude Code reads AGENTS.md, so it can go once its content is in \
             AGENTS.md."
                .to_string(),
        );
    }
    Ok(InstallReport { changes, notes })
}

/// Refuses removals that reach what an enabled projection keeps or
/// writes: a disabled mirror linked to an enabled one is one folder, so
/// removing its files would empty the other (review of 6af00f9). Compared
/// by the landings planned, which apply holds every change to, and by file
/// identity there, never by the paths again: a link gone for a moment and
/// back would skip a fresh lookup (review of a5ba31a).
fn refuse_shared_removals(
    root: &Path,
    removals: &[Planned],
    enabled: &[Planned],
) -> Result<(), RunError> {
    #[cfg(test)]
    mdkg_session::install::test_points::fire("guard");
    let tree = tree(root)?;
    let landed = |p: &Planned| p.at.folder.join(&p.at.name);
    let kept: Vec<(PathBuf, Option<at::FileId>)> = enabled
        .iter()
        .map(|p| (landed(p), tree.identity(&p.at)))
        .collect();
    for r in removals {
        let gone = landed(r);
        let id = tree.identity(&r.at);
        // Each removal was planned from a file that was there: one that
        // isn't now was moved while install ran, and an alias of it (a
        // case-only spelling, a link) can't be told apart (review of
        // edcc1c4).
        if !matches!(id, Some(at::FileId::Existing(..))) {
            let mut e = RunError::failure(
                CODE_CONFLICT,
                format!(
                    "{} changed while install ran, so nothing was installed",
                    rel(root, &r.path)
                ),
            )
            .with_hint("run install again");
            e.path = Some(rel(root, &r.path));
            return Err(e);
        }
        // One file under two landings counts as shared, whatever the
        // landings: proving two entries apart raced (reviews of 49584b6 and
        // 8a14005) or missed a bind mount (review of 2970ae6). A separate
        // hard link in another mirror is refused too; breaking the link
        // lets the disable through.
        let shared = kept
            .iter()
            .any(|(k, kid)| k.starts_with(&gone) || *kid == id);
        if shared {
            let mut e = RunError::failure(
                CODE_CONFLICT,
                format!(
                    "{} is also where an enabled projection's files are (through a link), so nothing was installed",
                    rel(root, &r.path)
                ),
            )
            .with_hint("disable both, or replace the link (or hard link) with a copy of its own");
            e.path = Some(rel(root, &r.path));
            return Err(e);
        }
    }
    #[cfg(test)]
    mdkg_session::install::test_points::fire("guarded");
    Ok(())
}

/// `hooks:git`, which is git config rather than a file: installed when
/// enabled, removed when disabled (hook_files::git_install); a note
/// saying which, or what a dry run would do.
fn git_hooks(
    root: &Path,
    server: &Server<'_>,
    projections: &Projections,
    disabled: &[&str],
    dry_run: bool,
) -> Result<Option<String>, RunError> {
    let name = projection::GIT_HOOKS;
    let (on, off) = (projections.git_hooks(), disabled.contains(&name));
    if !on && !off {
        return Ok(None);
    }
    let what = if on {
        "core.hooksPath names mdkg's git hooks, which run the folder it named before"
    } else {
        "core.hooksPath is back to the folder it named before mdkg's git hooks"
    };
    if dry_run {
        if on {
            hook_files::git_install_preflight(root)?;
        }
        return Ok(Some(format!("dry run: {name}: {what}")));
    }
    if on {
        hook_files::git_install(root, server.command)?;
    } else {
        hook_files::git_uninstall(root)?;
    }
    Ok(Some(format!("{name}: {what}")))
}

/// `mdkg install --undo`: puts back every file install changed in this
/// project, as it was before install first changed it, and refuses (with
/// nothing changed) where a file was edited since install last wrote it.
/// It can be run again after a crash, of install or of undo: a file already
/// as it was before is left alone. With `dry_run`, reports what would
/// change and changes nothing (a scratch folder it checks names in comes
/// and goes).
/// The files are [`undo_files`]'s; `hooks:git` is this one's.
pub fn undo(root: &Path, dir: &Path, dry_run: bool) -> Result<InstallReport, RunError> {
    let _held = lock_undo(Some(dir))?;
    undo_all(root, dir, dry_run).map_err(|mut e| {
        if let Some(m) = e.message.strip_suffix("so nothing was installed") {
            e.message = format!("{m}so nothing was undone");
            e.hint = e.hint.map(|h| {
                if h == "fix the file by hand, or move it aside and run install again" {
                    "fix the file by hand, then run install --undo again".into()
                } else {
                    h.replace("run install again", "run install --undo again")
                }
            });
        }
        e
    })
}

fn undo_all(root: &Path, dir: &Path, dry_run: bool) -> Result<InstallReport, RunError> {
    let Some(report) = undo_files(root, dir, dry_run)? else {
        // `hooks:git` changes git config, not a file, so an install that
        // only enabled it (a projection already configured) records none;
        // its folder in the git common dir is the record.
        if hook_files::git_installed_here(root) {
            let note = if dry_run {
                "dry run: hooks:git: core.hooksPath would go back to the folder it named before"
            } else {
                hook_files::git_uninstall(root)?;
                "hooks:git: core.hooksPath is back to the folder it named before mdkg's git hooks"
            };
            return Ok(InstallReport {
                changes: Vec::new(),
                notes: vec![note.into()],
            });
        }
        return Err(RunError::usage(
            CODE_UNDO_CHANGED,
            "there's no install to undo here: install hasn't recorded any change",
        ));
    };
    // `hooks:git` is git config, not a file: undo puts back what install
    // changed since it first ran here, so it goes even where the
    // projection was configured before (a later install puts it back). Its
    // folder is the repository's: only the worktree whose install wrote it
    // last removes it.
    if !dry_run && hook_files::git_installed_here(root) {
        hook_files::git_uninstall(root)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_session::install::ignore::{exclude_lines, ignore_files, unexclude_lines};
    use mdkg_session::install::mirrors::sync_skills;
    use mdkg_session::install::record::{check_records, repair_records, set_aside_stale};
    use mdkg_session::install::test_points::{
        CHECKOUT_ID, CODE_READ, CODE_WRITE, EXCLUDE_RECORD, IGNORE_RECORD, MAX_SKILL_DEPTH, NEXT,
        apply_all, checkout_stamp, exclude_record_lines, fire, mode, on, pause, record_after,
        record_before, root, sha256, skill,
    };

    #[test]
    fn agents_block_uses_the_public_command_and_work_location() {
        let block = agents_block("/opt/private path/mdkg-next");
        assert_eq!(block, agents_block("mdkg"));
        assert!(block.contains("`mdkg claim <path>`") && block.contains("`mdkg done <id>`"));
        assert!(block.contains("work.location") && block.contains(".mdkg/README.md"));
        assert!(!block.contains("/opt/private") && !block.contains("work.committed"));
        assert_eq!(block.matches(BLOCK_START).count(), 1);
        assert_eq!(block.matches(BLOCK_END).count(), 1);
    }

    #[test]
    fn install_points_to_the_init_readme_only_when_present() {
        let r = root("readme-note");
        let first = install_with(&r, &DEFAULT_SERVER, &Projections::none(), &[], false, None)
            .expect("install without guide");
        assert!(!first.notes.iter().any(|n| n.contains(".mdkg/README.md")));
        fs::create_dir_all(r.join(".mdkg")).expect("graph folder");
        fs::write(r.join(".mdkg/README.md"), "project setup\n").expect("guide");
        let second = install_with(&r, &DEFAULT_SERVER, &Projections::none(), &[], false, None)
            .expect("install with guide");
        assert!(second.notes.iter().any(|n| n.contains(".mdkg/README.md")));
        fs::remove_dir_all(r).expect("clean fixture");
    }

    /// At the start of `apply`, after every check.
    fn on_apply(f: impl FnOnce() + 'static) {
        on("apply", f);
    }

    /// Before the first skill source file is read, after they're listed.
    fn on_source(f: impl FnOnce() + 'static) {
        on("source", f);
    }

    /// After the first path is located.
    fn on_after_locate(f: impl FnOnce() + 'static) {
        on("locate", f);
    }

    #[test]
    fn a_sync_writes_exactly_the_enabled_projections() {
        let r = root("projections");
        skill(&r, &[]);
        let only = Projections::of(&["mcp:claude", "skills:.claude/skills"]);
        let report = install_with(&r, &DEFAULT_SERVER, &only, &[], false, None).expect("install");
        let paths: Vec<&str> = report.changes.iter().map(|c| c.path.as_str()).collect();
        assert!(paths.contains(&".mcp.json"), "{paths:?}");
        assert!(r.join(".claude/skills/s/SKILL.md").is_file());
        for absent in [
            "AGENTS.md",
            "opencode.json",
            ".codex/config.toml",
            ".agents/skills",
        ] {
            assert!(!r.join(absent).exists(), "{absent}");
        }
        assert!(
            report.notes.iter().all(|n| !n.contains("Codex")),
            "{:?}",
            report.notes
        );
        // None: nothing at all.
        let bare = root("projections-none");
        skill(&bare, &[]);
        let report = install_with(
            &bare,
            &DEFAULT_SERVER,
            &Projections::none(),
            &[],
            false,
            None,
        )
        .expect("install");
        assert!(report.changes.is_empty(), "{:?}", report.changes);
        assert_eq!(fs::read_dir(&bare).expect("ls").count(), 1, "only .mdkg");
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(bare);
    }

    #[test]
    fn disabling_removes_only_mdkgs_part() {
        let r = root("disable");
        skill(&r, &[]);
        fs::write(
            r.join(".mcp.json"),
            "{\"mcpServers\": {\"other\": {\"command\": \"x\"}}}\n",
        )
        .expect("w");
        fs::write(r.join("AGENTS.md"), "# Mine\n\nKeep this.\n").expect("w");
        let all = Projections::of(projection::LEGACY);
        install_with(&r, &DEFAULT_SERVER, &all, &[], false, None).expect("install");
        assert!(
            fs::read_to_string(r.join("AGENTS.md"))
                .expect("r")
                .contains(BLOCK_START)
        );
        let instructions = fs::read_to_string(r.join("AGENTS.md")).expect("AGENTS");
        assert_eq!(instructions.matches("$MDKG_BIN").count(), 1);
        assert!(instructions.contains("never fall back to a bare mdkg command"));
        install_with(&r, &DEFAULT_SERVER, &all, &[], false, None).expect("sync");
        assert_eq!(
            fs::read_to_string(r.join("AGENTS.md")).expect("AGENTS"),
            instructions,
            "instruction sync is idempotent"
        );
        let left = all.with(&[], projection::LEGACY);
        install_with(&r, &DEFAULT_SERVER, &left, projection::LEGACY, false, None).expect("disable");
        // The other server and the user's text stay; files only mdkg wrote go.
        let mcp: Value = serde_json::from_str(&fs::read_to_string(r.join(".mcp.json")).expect("r"))
            .expect("json");
        assert!(
            mcp.pointer("/mcpServers/other").is_some() && mcp.pointer("/mcpServers/mdkg").is_none(),
            "{mcp}"
        );
        assert_eq!(
            fs::read_to_string(r.join("AGENTS.md")).expect("r"),
            "# Mine\n\nKeep this.\n"
        );
        assert!(!r.join("opencode.json").exists() && !r.join(".codex/config.toml").exists());
        for m in projection::MIRRORS {
            assert!(
                !r.join(m).join("s").exists() && !r.join(m).join(MANAGED_LIST).exists(),
                "{m}"
            );
        }
        assert!(
            r.join(".mdkg/skills/s/SKILL.md").is_file(),
            "the canonical skill stays"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn enabling_and_disabling_record_the_list_in_the_same_change() {
        let r = root("changing");
        let undo_at = root("changing-undo").join("u");
        skill(&r, &[]);
        let config = "{\n    \"schema_version\": 3,\n    \"projections\": []\n}\n";
        fs::write(r.join(".mdkg/config.json"), config).expect("w");
        let listed = |r: &Path| -> Value {
            let v: Value =
                serde_json::from_str(&fs::read_to_string(r.join(".mdkg/config.json")).expect("r"))
                    .expect("json");
            v["projections"].clone()
        };
        // A dry run names the config's change and writes nothing.
        let report = install_changing(&r, &DEFAULT_SERVER, &["mcp:claude"], &[], true, None)
            .expect("dry run");
        assert!(
            actions(&report).contains(&(".mdkg/config.json".into(), Action::Updated)),
            "{:?}",
            report.changes
        );
        assert_eq!(
            fs::read_to_string(r.join(".mdkg/config.json")).expect("r"),
            config
        );
        assert!(!r.join(".mcp.json").exists());
        // Enabled: listed, in the file's own indentation, and synced.
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["mcp:claude"],
            &[],
            false,
            Some(&undo_at),
        )
        .expect("enable");
        assert_eq!(listed(&r), serde_json::json!(["mcp:claude"]));
        assert!(
            fs::read_to_string(r.join(".mdkg/config.json"))
                .expect("r")
                .contains("\n    \"projections\"")
        );
        assert!(r.join(".mcp.json").is_file() && !r.join("AGENTS.md").exists());
        // Undo takes back the list with the files.
        undo(&r, &undo_at, false).expect("undo");
        assert_eq!(
            fs::read_to_string(r.join(".mdkg/config.json")).expect("r"),
            config
        );
        assert!(!r.join(".mcp.json").exists());
        // Disabled: off the list, and mdkg's part removed.
        install_changing(&r, &DEFAULT_SERVER, &["agents-md"], &[], false, None).expect("enable");
        install_changing(&r, &DEFAULT_SERVER, &[], &["agents-md"], false, None).expect("disable");
        assert_eq!(listed(&r), serde_json::json!([]));
        assert!(!r.join("AGENTS.md").exists());
        // One name both ways is refused before anything is read.
        let e = install_changing(
            &r,
            &DEFAULT_SERVER,
            &["mcp:codex"],
            &["mcp:codex"],
            false,
            None,
        )
        .expect_err("both");
        assert!(e.message.contains("both"), "{}", e.message);
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(undo_at.parent().expect("parent"));
    }

    #[test]
    fn hooks_project_their_canonical_files_and_leave_the_users_own() {
        let r = root("hooks");
        let undo_at = root("hooks-undo").join("u");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        let fragment = "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"mdkg hook stop --harness claude\"}]}]}}\n";
        fs::create_dir_all(r.join(".mdkg/hooks/claude")).expect("d");
        fs::write(r.join(".mdkg/hooks/claude/settings.json"), fragment).expect("w");
        fs::create_dir_all(r.join(".mdkg/hooks/opencode/mdkg")).expect("d");
        fs::write(
            r.join(".mdkg/hooks/opencode/mdkg/server.ts"),
            "export const Mdkg = 1;\n",
        )
        .expect("w");
        fs::create_dir_all(r.join(".claude")).expect("d");
        let user = "{\"model\": \"opus\", \"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"./notify.sh\"}]}]}}\n";
        fs::write(r.join(".claude/settings.local.json"), user).expect("w");
        // dec-01a18ee0 item 11: the team's shared settings are never written.
        let shared = "{\"permissions\": {\"allow\": [\"Bash(ls)\"]}}\n";
        fs::write(r.join(".claude/settings.json"), shared).expect("w");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["hooks:claude", "hooks:opencode"],
            &[],
            false,
            Some(&undo_at),
        )
        .expect("enable");
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(r.join(".claude/settings.local.json")).expect("r"),
        )
        .expect("json");
        assert_eq!(settings["model"], "opus");
        let stop = settings["hooks"]["Stop"].as_array().expect("Stop");
        assert_eq!(stop.len(), 2, "{settings}");
        assert_eq!(stop[0]["hooks"][0]["command"], "./notify.sh");
        assert_eq!(
            fs::read_to_string(r.join(".opencode/plugins/mdkg/server.ts")).expect("r"),
            "export const Mdkg = 1;\n"
        );
        assert_eq!(hook_files::status(&r, Harness::Claude), None);
        assert!(
            hook_files::status(&r, Harness::OpenCode)
                .unwrap()
                .contains("customized; shell routing is unverified")
        );
        // Undo puts the user's file back as it was.
        undo(&r, &undo_at, false).expect("undo");
        assert_eq!(
            fs::read_to_string(r.join(".claude/settings.local.json")).expect("r"),
            user
        );
        assert!(!r.join(".opencode").exists());
        assert!(hook_files::status(&r, Harness::Claude).is_some());
        // Disabled: only mdkg's entries and file go.
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["hooks:claude", "hooks:opencode"],
            &[],
            false,
            None,
        )
        .expect("enable");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &[],
            &["hooks:claude", "hooks:opencode"],
            false,
            None,
        )
        .expect("disable");
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(r.join(".claude/settings.local.json")).expect("r"),
        )
        .expect("json");
        assert_eq!(settings, serde_json::from_str::<Value>(user).expect("json"));
        assert!(!r.join(".opencode/plugins/mdkg/server.ts").exists());
        assert!(
            r.join(".mdkg/hooks/claude/settings.json").is_file(),
            "canonical stays"
        );
        assert_eq!(
            fs::read_to_string(r.join(".claude/settings.json")).expect("r"),
            shared
        );
        // A plugin someone changed isn't removed.
        install_changing(&r, &DEFAULT_SERVER, &["hooks:opencode"], &[], false, None)
            .expect("enable");
        fs::write(r.join(".opencode/plugins/mdkg/server.ts"), "// mine\n").expect("w");
        let e = install_changing(&r, &DEFAULT_SERVER, &[], &["hooks:opencode"], false, None)
            .expect_err("someone's own");
        assert!(e.message.contains("by hand"), "{}", e.message);
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(undo_at.parent().expect("parent"));
    }

    #[test]
    fn claudes_hooks_left_in_the_shared_settings_are_noted_never_edited() {
        // dec-01a18ee0 item 11: an install from before the move left mdkg's
        // hooks in the shared `.claude/settings.json`. A sync says so and
        // leaves the file as it is; its old record still counts as
        // installed here.
        let r = root("legacyclaude");
        let undo_at = root("legacyclaude-undo").join("u");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        fs::create_dir_all(r.join(".claude")).expect("d");
        let shared = "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"/old/mdkg hook stop --harness claude\"}]}]}}\n";
        fs::write(r.join(".claude/settings.json"), shared).expect("w");
        assert!(hook_files::legacy_claude_hooks(&r, &r));
        let report = install_changing(
            &r,
            &DEFAULT_SERVER,
            &["hooks:claude"],
            &[],
            false,
            Some(&undo_at),
        )
        .expect("enable");
        assert!(
            report.notes.iter().any(|n| n.contains(
                ".claude/settings.json still holds mdkg's hooks from an earlier install"
            )),
            "{:?}",
            report.notes
        );
        assert_eq!(
            fs::read_to_string(r.join(".claude/settings.json")).expect("r"),
            shared
        );
        assert!(r.join(".claude/settings.local.json").is_file());
        // A record of the old target is an install here: not skipped.
        let manifest = undo_at.join("manifest.json");
        let text = fs::read_to_string(&manifest).expect("manifest");
        assert!(text.contains("\".claude/settings.local.json\""), "{text}");
        let text = text.replace(
            "\".claude/settings.local.json\"",
            "\".claude/settings.json\"",
        );
        fs::write(&manifest, text).expect("w");
        let listed =
            Projections::from_config(&json!({"projections": ["hooks:claude"]})).expect("listed");
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, false, &[]);
        assert!(skipped.is_empty(), "{skipped:?}");
        // With no mdkg entry left there, no note, and the old record is
        // no opt-in any more (#13434 finding 3).
        fs::write(r.join(".claude/settings.json"), "{\"model\": \"opus\"}\n").expect("w");
        assert!(!hook_files::legacy_claude_hooks(&r, &r));
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, false, &[]);
        assert_eq!(skipped, ["hooks:claude"]);
        // An install with --binary left another program's entries: they're
        // mdkg's when they're the canonical ones (#13434 finding 4).
        let custom = fs::read_to_string(r.join(".mdkg/hooks/claude/settings.json"))
            .expect("canonical")
            .replace("mdkg hook", "company-agent hook");
        fs::write(r.join(".mdkg/hooks/claude/settings.json"), &custom).expect("w");
        fs::write(r.join(".claude/settings.json"), &custom).expect("w");
        assert!(hook_files::legacy_claude_hooks(&r, &r));
        // Never read through a link or past the cap (#13434 finding 2).
        fs::remove_file(r.join(".claude/settings.json")).expect("rm");
        std::os::unix::fs::symlink("/dev/zero", r.join(".claude/settings.json")).expect("ln");
        assert!(!hook_files::legacy_claude_hooks(&r, &r));
        fs::remove_file(r.join(".claude/settings.json")).expect("rm");
        fs::write(
            r.join(".claude/settings.json"),
            " ".repeat(2 << 20) + &custom,
        )
        .expect("w");
        assert!(!hook_files::legacy_claude_hooks(&r, &r));
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(undo_at.parent().expect("parent"));
    }

    #[test]
    fn hook_detection_reads_exactly_what_says_a_hook_is_installed() {
        // #13893: an entry with an mdkg hook beside the user's command is
        // mdkg's; the canonical file is read capped, from the source (the
        // graph cache in ref mode); a record kept after a disable is no
        // opt-in.
        let r = root("hookdetect");
        let source = root("hookdetect-cache");
        let undo_at = root("hookdetect-undo").join("u");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        fs::create_dir_all(r.join(".claude")).expect("d");
        let mixed = "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"mdkg hook stop\"}, {\"type\": \"command\", \"command\": \"notify-send done\"}]}]}}\n";
        fs::write(r.join(".claude/settings.json"), mixed).expect("w");
        assert!(hook_files::legacy_claude_hooks(&r, &r));
        // A canonical file linked to a device is never read.
        let canonical = r.join(".mdkg/hooks/claude/settings.json");
        fs::create_dir_all(canonical.parent().expect("parent")).expect("d");
        std::os::unix::fs::symlink("/dev/zero", &canonical).expect("ln");
        fs::write(r.join(".claude/settings.json"), "{\"model\": \"opus\"}\n").expect("w");
        assert!(!hook_files::legacy_claude_hooks(&r, &r));
        fs::remove_file(&canonical).expect("rm");
        // In ref mode the canonical entries are the cache's: a custom
        // binary's legacy entries are found there, not in the checkout.
        let custom = "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"company-agent hook stop\"}]}]}}\n";
        let in_cache = source.join(".mdkg/hooks/claude/settings.json");
        fs::create_dir_all(in_cache.parent().expect("parent")).expect("d");
        fs::write(&in_cache, custom).expect("w");
        fs::write(r.join(".claude/settings.json"), custom).expect("w");
        assert!(hook_files::legacy_claude_hooks(&source, &r));
        assert!(!hook_files::legacy_claude_hooks(&r, &r));
        // A canonical command beside the user's own, in one entry (#14098).
        let mixed_custom = "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"company-agent hook stop\"}, {\"type\": \"command\", \"command\": \"notify-send done\"}]}]}}\n";
        fs::write(r.join(".claude/settings.json"), mixed_custom).expect("w");
        assert!(hook_files::legacy_claude_hooks(&source, &r));
        fs::write(r.join(".claude/settings.json"), custom).expect("w");
        // A record of the current target counts only while the hooks are
        // in it.
        fs::remove_file(r.join(".claude/settings.json")).expect("rm");
        fs::write(
            r.join(".mdkg/config.json"),
            "{\"projections\": [\"hooks:claude\"]}\n",
        )
        .expect("w");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["hooks:claude"],
            &[],
            false,
            Some(&undo_at),
        )
        .expect("enable");
        let listed =
            Projections::from_config(&json!({"projections": ["hooks:claude"]})).expect("listed");
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, false, &[]);
        assert!(skipped.is_empty(), "{skipped:?}");
        fs::write(
            r.join(".claude/settings.local.json"),
            "{\"model\": \"opus\"}\n",
        )
        .expect("w");
        // A file that drifted still syncs; one disabled here doesn't.
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, false, &[]);
        assert!(skipped.is_empty(), "drift: {skipped:?}");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["hooks:claude"],
            &[],
            false,
            Some(&undo_at),
        )
        .expect("resync");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &[],
            &["hooks:claude"],
            false,
            Some(&undo_at),
        )
        .expect("disable");
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, false, &[]);
        assert_eq!(skipped, ["hooks:claude"], "disabled here");
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, true, &[]);
        assert!(skipped.is_empty(), "--hooks asks again");
        // #14098 major 4: an earlier install's record at the shared file,
        // which still holds mdkg's hooks, is no opt-in once disabled here.
        let manifest = undo_at.join("manifest.json");
        let mut m: Value =
            serde_json::from_slice(&fs::read(&manifest).expect("manifest")).expect("json");
        let mut legacy = m["records"][0].clone();
        legacy["path"] = json!(hook_files::LEGACY_CLAUDE_TARGET);
        m["records"].as_array_mut().expect("records").push(legacy);
        fs::write(&manifest, m.to_string()).expect("w");
        fs::write(r.join(hook_files::LEGACY_CLAUDE_TARGET), mixed).expect("w");
        assert!(hook_files::legacy_claude_hooks(&r, &r));
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, false, &[]);
        assert_eq!(skipped, ["hooks:claude"], "legacy, disabled here");
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(&source);
        let _ = fs::remove_dir_all(undo_at.parent().expect("parent"));
    }

    #[cfg(unix)]
    #[test]
    fn a_disable_is_recorded_before_the_hooks_are_removed() {
        // #14098 major 3: a disable interrupted after the marker leaves the
        // hook marked off, never a disabled one that looks opted in.
        use std::os::unix::fs::PermissionsExt as _;
        let r = root("offfirst");
        let undo_at = root("offfirst-undo").join("u");
        skill(&r, &[]);
        fs::write(
            r.join(".mdkg/config.json"),
            "{\"projections\": [\"hooks:codex\"]}\n",
        )
        .expect("w");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["hooks:codex"],
            &[],
            false,
            Some(&undo_at),
        )
        .expect("enable");
        let codex = r.join(".codex");
        assert!(codex.join("hooks.json").is_file());
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o555)).expect("ro");
        let failed = install_changing(
            &r,
            &DEFAULT_SERVER,
            &[],
            &["hooks:codex"],
            false,
            Some(&undo_at),
        );
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).expect("rw");
        assert!(failed.is_err(), "the removal fails");
        assert_eq!(hooks_off(&undo_at), ["hooks:codex"]);
        let listed =
            Projections::from_config(&json!({"projections": ["hooks:codex"]})).expect("listed");
        let (_, skipped) = opted_in(&r, &r, Some(&undo_at), &listed, false, &[]);
        assert_eq!(skipped, ["hooks:codex"], "not recreated");
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(undo_at.parent().expect("parent"));
    }

    #[test]
    fn claudes_per_user_settings_are_never_written_through_a_link() {
        // #13434 finding 1: a settings.local.json linked to the shared
        // settings would put the hooks in the committed file.
        let r = root("personallink");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        fs::create_dir_all(r.join(".claude")).expect("d");
        let team = "{\"model\": \"opus\"}\n";
        fs::write(r.join(".claude/settings.json"), team).expect("w");
        std::os::unix::fs::symlink("settings.json", r.join(".claude/settings.local.json"))
            .expect("ln");
        let e = install_changing(&r, &DEFAULT_SERVER, &["hooks:claude"], &[], false, None)
            .expect_err("refused");
        assert!(e.message.contains("is a link"), "{e:?}");
        assert_eq!(
            fs::read_to_string(r.join(".claude/settings.json")).expect("r"),
            team
        );
        // Disabling doesn't write through it either.
        let e = install_changing(&r, &DEFAULT_SERVER, &[], &["hooks:claude"], false, None)
            .expect_err("refused");
        assert!(e.message.contains("is a link"), "{e:?}");
        assert_eq!(
            fs::read_to_string(r.join(".claude/settings.json")).expect("r"),
            team
        );
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn disabling_never_removes_what_may_be_someone_elses() {
        let fresh = |name: &str| {
            let r = root(name);
            skill(&r, &[]);
            fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
            r
        };
        // A second start marker before the user's rules: refused, untouched.
        let r = fresh("disable-markers");
        install_changing(&r, &DEFAULT_SERVER, &["agents-md"], &[], false, None).expect("enable");
        let text = fs::read_to_string(r.join("AGENTS.md")).expect("r");
        let odd = format!("{BLOCK_START}\nMy rules.\n{text}");
        fs::write(r.join("AGENTS.md"), &odd).expect("w");
        install_changing(&r, &DEFAULT_SERVER, &[], &["agents-md"], false, None)
            .expect_err("doubled markers");
        assert_eq!(fs::read_to_string(r.join("AGENTS.md")).expect("r"), odd);
        let _ = fs::remove_dir_all(&r);
        // v0.1's block alone: disabling takes it out, keeping the rest.
        let r = fresh("disable-legacy");
        fs::write(
            r.join("AGENTS.md"),
            format!("# Mine\n\nKeep this.\n\n{LEGACY_START}\nold\n{LEGACY_END}\n"),
        )
        .expect("w");
        fs::write(
            r.join(".mdkg/config.json"),
            "{\"projections\": [\"agents-md\"]}\n",
        )
        .expect("w");
        install_changing(&r, &DEFAULT_SERVER, &[], &["agents-md"], false, None).expect("disable");
        assert_eq!(
            fs::read_to_string(r.join("AGENTS.md")).expect("r"),
            "# Mine\n\nKeep this.\n"
        );
        let _ = fs::remove_dir_all(&r);
        // The user's own $schema stays with the file.
        let r = fresh("disable-schema");
        fs::write(r.join("opencode.json"), "{\"$schema\": \"./team.json\"}\n").expect("w");
        install_changing(&r, &DEFAULT_SERVER, &["mcp:opencode"], &[], false, None).expect("enable");
        install_changing(&r, &DEFAULT_SERVER, &[], &["mcp:opencode"], false, None)
            .expect("disable");
        let v: Value =
            serde_json::from_str(&fs::read_to_string(r.join("opencode.json")).expect("kept"))
                .expect("json");
        assert_eq!(v, json!({"$schema": "./team.json"}));
        let _ = fs::remove_dir_all(&r);
    }

    #[cfg(unix)]
    #[test]
    fn disabling_a_mirror_linked_to_an_enabled_one_is_refused() {
        let r = root("disable-linked");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        fs::create_dir_all(r.join(".agents/skills")).expect("d");
        fs::create_dir_all(r.join(".claude")).expect("d");
        std::os::unix::fs::symlink("../.agents/skills", r.join(".claude/skills")).expect("ln");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["skills:.agents/skills", "skills:.claude/skills"],
            &[],
            false,
            None,
        )
        .expect("enable");
        assert!(r.join(".agents/skills/s/SKILL.md").is_file());
        for (gone, kept) in [
            (".claude/skills", ".agents/skills"),
            (".agents/skills", ".claude/skills"),
        ] {
            let e = install_changing(
                &r,
                &DEFAULT_SERVER,
                &[],
                &[if gone == ".claude/skills" {
                    "skills:.claude/skills"
                } else {
                    "skills:.agents/skills"
                }],
                false,
                None,
            )
            .expect_err("one folder");
            assert!(e.message.contains("through a link"), "{}", e.message);
            assert!(r.join(kept).join("s/SKILL.md").is_file(), "{kept}");
        }
        // The link gone while the guard looks, and back before apply: the
        // planned landings still say it's one folder (review of a5ba31a).
        let link = r.join(".claude/skills");
        let gone = link.clone();
        on("guard", move || fs::remove_file(&gone).expect("unlink"));
        on("guarded", move || {
            std::os::unix::fs::symlink("../.agents/skills", &link).expect("relink")
        });
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &[],
            &["skills:.claude/skills"],
            false,
            None,
        )
        .expect_err("one folder");
        assert!(r.join(".agents/skills/s/SKILL.md").is_file());
        assert!(r.join(".agents/skills").join(MANAGED_LIST).is_file());
        let _ = fs::remove_dir_all(&r);
    }

    #[cfg(unix)]
    #[test]
    fn the_removal_guard_tells_one_entry_from_one_file() {
        // A file a removal was planned from, moved away while the guard
        // looks and back before apply: refused, nothing changed (review of
        // edcc1c4).
        let r = root("guard-moved");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        install_changing(&r, &DEFAULT_SERVER, &["mcp:opencode"], &[], false, None).expect("enable");
        let config = fs::read_to_string(r.join(".mdkg/config.json")).expect("r");
        let file = r.join("opencode.json");
        let away = r.join("opencode.json.away");
        let before = fs::read(&file).expect("r");
        let (a, b) = (file.clone(), away.clone());
        on("guard", move || fs::rename(&a, &b).expect("away"));
        let (a, b) = (file.clone(), away.clone());
        on("guarded", move || fs::rename(&b, &a).expect("back"));
        let e = install_changing(&r, &DEFAULT_SERVER, &[], &["mcp:opencode"], false, None)
            .expect_err("moved");
        assert!(
            e.message.contains("changed while install ran"),
            "{}",
            e.message
        );
        // The refusal comes before `guarded`: put the file back as it would.
        fire("guarded");
        assert_eq!(fs::read(&file).expect("r"), before);
        assert_eq!(
            fs::read_to_string(r.join(".mdkg/config.json")).expect("r"),
            config
        );
        let _ = fs::remove_dir_all(&r);
        // Two mirrors of their own whose files are hard links: one file,
        // whatever the paths.
        let r = root("guard-hardlink");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        install_changing(
            &r,
            &DEFAULT_SERVER,
            &["skills:.agents/skills", "skills:.claude/skills"],
            &[],
            false,
            None,
        )
        .expect("enable");
        let linked = r.join(".claude/skills/s/SKILL.md");
        fs::remove_file(&linked).expect("rm");
        fs::hard_link(r.join(".agents/skills/s/SKILL.md"), &linked).expect("ln");
        // One file, so refused, as a bind mount would be (review of
        // 2970ae6); both entries stay.
        let e = install_changing(
            &r,
            &DEFAULT_SERVER,
            &[],
            &["skills:.claude/skills"],
            false,
            None,
        )
        .expect_err("one file");
        assert!(e.message.contains("through a link"), "{}", e.message);
        assert!(linked.exists());
        assert!(r.join(".agents/skills/s/SKILL.md").is_file());
        let _ = fs::remove_dir_all(&r);
        // A case-only alias (on a disk that folds case): the removal's
        // opencode.json and the enabled .mcp.json -> OPENCODE.JSON are one
        // file, so refused (review of 49584b6).
        let r = root("guard-alias");
        fs::write(r.join("probe"), "").expect("w");
        if !r.join("PROBE").exists() {
            let _ = fs::remove_dir_all(&r);
            return;
        }
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        install_changing(&r, &DEFAULT_SERVER, &["mcp:opencode"], &[], false, None).expect("enable");
        // The file spelled OPENCODE.JSON on disk; install still names it
        // opencode.json.
        fs::rename(r.join("opencode.json"), r.join("tmp.json")).expect("mv");
        fs::rename(r.join("tmp.json"), r.join("OPENCODE.JSON")).expect("mv");
        std::os::unix::fs::symlink("OPENCODE.JSON", r.join(".mcp.json")).expect("ln");
        fs::write(
            r.join(".mdkg/config.json"),
            "{\"projections\": [\"mcp:opencode\", \"mcp:claude\"]}\n",
        )
        .expect("w");
        let before = fs::read(r.join("OPENCODE.JSON")).expect("r");
        let e = install_changing(&r, &DEFAULT_SERVER, &[], &["mcp:opencode"], false, None)
            .expect_err("one entry");
        assert!(e.message.contains("through a link"), "{}", e.message);
        assert_eq!(fs::read(r.join("OPENCODE.JSON")).expect("r"), before);
        let _ = fs::remove_dir_all(&r);
        // The same in a folder (review of 8a14005): Codex's hooks.json,
        // spelled HOOKS.JSON on disk, and Claude's settings.local.json
        // linked to it hold the same hooks.
        let r = root("guard-parent");
        skill(&r, &[]);
        let fragment = "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"mdkg hook stop\"}]}]}}\n";
        for h in ["claude/settings.json", "codex/hooks.json"] {
            let c = r.join(".mdkg/hooks").join(h);
            fs::create_dir_all(c.parent().expect("parent")).expect("d");
            fs::write(c, fragment).expect("w");
        }
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        install_changing(&r, &DEFAULT_SERVER, &["hooks:codex"], &[], false, None).expect("enable");
        fs::rename(r.join(".codex/hooks.json"), r.join(".codex/tmp.json")).expect("mv");
        fs::rename(r.join(".codex/tmp.json"), r.join(".codex/HOOKS.JSON")).expect("mv");
        fs::create_dir_all(r.join(".claude")).expect("d");
        std::os::unix::fs::symlink(
            "../.codex/HOOKS.JSON",
            r.join(".claude/settings.local.json"),
        )
        .expect("ln");
        fs::write(
            r.join(".mdkg/config.json"),
            "{\"projections\": [\"hooks:claude\", \"hooks:codex\"]}\n",
        )
        .expect("w");
        let before = fs::read(r.join(".codex/HOOKS.JSON")).expect("r");
        let e = install_changing(&r, &DEFAULT_SERVER, &[], &["hooks:codex"], false, None)
            .expect_err("one entry");
        // Claude's per-user file is never written through a link at all
        // now (#13434), which refuses this first.
        assert!(
            e.message.contains("through a link") || e.message.contains("is a link"),
            "{}",
            e.message
        );
        assert_eq!(fs::read(r.join(".codex/HOOKS.JSON")).expect("r"), before);
        let _ = fs::remove_dir_all(&r);
    }

    fn actions(r: &InstallReport) -> Vec<(String, Action)> {
        r.changes
            .iter()
            .map(|c| (c.path.clone(), c.action))
            .collect()
    }

    #[test]
    fn a_fresh_project_gets_every_file_and_a_second_run_changes_nothing() {
        let r = root("fresh");
        fs::create_dir_all(r.join(".mdkg/skills/review/scripts")).expect("skill");
        fs::write(
            r.join(".mdkg/skills/review/SKILL.md"),
            "---\nname: review\n---\n",
        )
        .expect("w");
        fs::write(r.join(".mdkg/skills/review/scripts/x.sh"), "echo\n").expect("w");
        fs::create_dir_all(r.join(".mdkg/skills/notes")).expect("not a skill");
        let first = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(
            first
                .changes
                .iter()
                .take(4)
                .all(|c| c.action == Action::Created)
        );
        let mcp: Value =
            serde_json::from_str(&fs::read_to_string(r.join(".mcp.json")).expect("r")).expect("j");
        assert_eq!(mcp["mcpServers"]["mdkg"]["args"][0], "mcp");
        let oc: Value =
            serde_json::from_str(&fs::read_to_string(r.join("opencode.json")).expect("r"))
                .expect("j");
        assert_eq!(oc["mcp"]["mdkg"]["command"], json!(["mdkg", "mcp"]));
        assert_eq!(
            fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
            "[mcp_servers.mdkg]\ncommand = \"mdkg\"\nargs = [\"mcp\"]\n"
        );
        assert!(
            fs::read_to_string(r.join("AGENTS.md"))
                .expect("r")
                .contains(BLOCK_START)
        );
        assert!(!r.join("CLAUDE.md").exists());
        for m in [".agents/skills", ".claude/skills"] {
            assert!(r.join(m).join("review/scripts/x.sh").is_file());
            assert!(!r.join(m).join("notes").exists());
        }
        let second = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(
            second.changes.iter().all(|c| c.action == Action::Unchanged),
            "{:?}",
            actions(&second)
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn existing_configs_keep_their_other_content() {
        let r = root("merge");
        fs::write(
            r.join(".mcp.json"),
            r#"{"mcpServers": {"other": {"command": "x"}}, "keep": 1}"#,
        )
        .expect("w");
        fs::create_dir_all(r.join(".codex")).expect("d");
        fs::write(
            r.join(".codex/config.toml"),
            "model = \"m\"\n\n[mcp_servers.mdkg]\ncommand = \"old\"\n\n[mcp_servers.other]\ncommand = \"y\"\n",
        )
        .expect("w");
        fs::write(r.join("AGENTS.md"), "# Mine\n\nKeep this.\n").expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let mcp: Value =
            serde_json::from_str(&fs::read_to_string(r.join(".mcp.json")).expect("r")).expect("j");
        assert_eq!(mcp["mcpServers"]["other"]["command"], "x");
        assert_eq!(mcp["keep"], 1);
        assert_eq!(
            fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
            "model = \"m\"\n\n[mcp_servers.mdkg]\ncommand = \"mdkg\"\nargs = [\"mcp\"]\n\n[mcp_servers.other]\ncommand = \"y\"\n"
        );
        let agents = fs::read_to_string(r.join("AGENTS.md")).expect("r");
        assert!(agents.starts_with("# Mine\n\nKeep this.\n\n<!-- mdkg:instructions:start -->"));
        assert!(
            agents.contains(&agents_block(DEFAULT_SERVER.command)),
            "{agents}"
        );
        // Updating the block replaces it in place.
        let edited = agents.replacen(BLOCK_START, &format!("{BLOCK_START}\nOld fixture text."), 1);
        assert_ne!(
            edited, agents,
            "the fixture must change the generated block"
        );
        fs::write(r.join("AGENTS.md"), format!("{edited}\nAfter.\n")).expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("again");
        let agents = fs::read_to_string(r.join("AGENTS.md")).expect("r");
        assert_eq!(agents.matches(BLOCK_START).count(), 1);
        assert!(
            agents.contains(&agents_block(DEFAULT_SERVER.command))
                && agents.ends_with("\nAfter.\n")
        );
        // v0.1's block is replaced in place, the text around it kept.
        fs::write(
            r.join("AGENTS.md"),
            "# Mine\n\n<!-- mdkg:harness:start -->\n## Working with mdkg\nold\n<!-- mdkg:harness:end -->\n\nAfter.\n",
        )
        .expect("w");
        let server = Server {
            command: "/opt/my tools/mdkg",
            ..DEFAULT_SERVER
        };
        install(&r, &server, false, None).expect("v0.1 block");
        let agents = fs::read_to_string(r.join("AGENTS.md")).expect("r");
        assert!(
            !agents.contains("mdkg:harness") && !agents.contains("old\n"),
            "{agents}"
        );
        assert!(agents.starts_with("# Mine\n\n<!-- mdkg:instructions:start -->"));
        assert!(
            agents.ends_with("<!-- mdkg:instructions:end -->\n\nAfter.\n"),
            "{agents}"
        );
        // The instruction block uses the public command regardless of
        // the executable spelling in MCP configs.
        assert!(agents.contains("`mdkg status`"), "{agents}");
        assert!(!agents.contains("/opt/my tools/mdkg"), "{agents}");
        // Both blocks: the current one replaced, v0.1's dropped.
        let both = format!(
            "{agents}\n<!-- mdkg:harness:start -->\nold\n<!-- mdkg:harness:end -->\nTail.\n"
        );
        fs::write(r.join("AGENTS.md"), &both).expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("both");
        let agents = fs::read_to_string(r.join("AGENTS.md")).expect("r");
        assert_eq!(agents.matches(BLOCK_START).count(), 1, "{agents}");
        assert!(
            !agents.contains("mdkg:harness") && agents.ends_with("Tail.\n"),
            "{agents}"
        );
        // Broken, doubled or crossed markers are refused, writing nothing.
        for bad in [
            format!("{agents}\n<!-- mdkg:harness:start -->\n"),
            format!("{agents}\n{agents}"),
            format!("{BLOCK_START}\n{LEGACY_START}\n{BLOCK_END}\n{LEGACY_END}\n"),
        ] {
            fs::write(r.join("AGENTS.md"), &bad).expect("w");
            let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("refused");
            assert_eq!(e.code, CODE_CONFLICT);
            assert_eq!(fs::read_to_string(r.join("AGENTS.md")).expect("r"), bad);
        }
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_sync_and_an_install_at_once_never_lose_installs_undo_record() {
        let r = root("undolock");
        let undo = r.with_extension("undo");
        fs::write(r.join("AGENTS.md"), "# Mine\n").expect("w");
        let (reached_tx, reached) = std::sync::mpsc::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel();
        *pause::AT.lock().expect("hook") = Some((r.clone(), reached_tx, resume_rx));
        std::thread::scope(|s| {
            // A no-op sync, paused right after it read the (empty) record.
            let sync = s.spawn(|| sync_skills(&r, false, Some(&undo)));
            reached.recv().expect("the sync reached its pause");
            let install = s.spawn(|| install(&r, &DEFAULT_SERVER, false, Some(&undo)));
            std::thread::sleep(std::time::Duration::from_millis(300));
            // Resumed before any check, so a failure never leaves the sync
            // waiting.
            let waited = !install.is_finished();
            resume.send(()).expect("resume");
            assert!(waited, "install waits for the sync's lock");
            sync.join().expect("sync").expect("synced");
            install.join().expect("install").expect("installed");
        });
        assert!(r.join(".mcp.json").exists());
        // The record install wrote survived the sync: undo puts it all back.
        undo_fn(&r, &undo);
        assert!(!r.join(".mcp.json").exists());
        assert_eq!(
            fs::read_to_string(r.join("AGENTS.md")).expect("r"),
            "# Mine\n"
        );
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(&undo);
    }

    fn undo_fn(r: &Path, dir: &Path) {
        undo(r, dir, false).expect("undone");
    }

    #[test]
    fn files_it_cant_merge_safely_are_refused() {
        let r = root("refuse");
        fs::write(r.join("opencode.json"), "{ // comment\n}").expect("w");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("jsonc");
        assert_eq!(e.code, CODE_CONFLICT);
        // Planned first: the files before it weren't written either.
        assert!(!r.join(".mcp.json").exists() && !r.join(".codex").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_dry_run_writes_nothing_and_stale_mirror_files_go() {
        let r = root("dry");
        fs::create_dir_all(r.join(".mdkg/skills/s")).expect("d");
        fs::write(r.join(".mdkg/skills/s/SKILL.md"), "x").expect("w");
        let dry = install(&r, &DEFAULT_SERVER, true, None).expect("dry");
        assert!(dry.changes.iter().any(|c| c.action == Action::Created));
        assert!(!r.join(".mcp.json").exists() && !r.join(".agents").exists());
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        fs::write(r.join(".claude/skills/s/old.md"), "stale").expect("w");
        fs::create_dir_all(r.join(".claude/skills/hand-made")).expect("d");
        fs::write(r.join(".claude/skills/hand-made/SKILL.md"), "mine").expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(!r.join(".claude/skills/s/old.md").exists());
        assert!(r.join(".claude/skills/hand-made/SKILL.md").is_file());
        let _ = fs::remove_dir_all(r);
    }

    /// The mdkg server's command and args in a Codex config, parsed.
    fn codex_server(r: &Path) -> (String, Vec<String>) {
        let text = fs::read_to_string(r.join(".codex/config.toml")).expect("r");
        let doc: toml_edit::DocumentMut = text.parse().expect("valid TOML");
        let entry = doc["mcp_servers"]["mdkg"].clone();
        let command = entry["command"].as_str().expect("command").to_string();
        let args = entry["args"]
            .as_array()
            .expect("args")
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        (command, args)
    }

    #[test]
    fn every_valid_spelling_of_the_codex_server_is_merged_in_place() {
        for (spelling, kept) in [
            (
                "[mcp_servers]\nmdkg = { command = \"x\" }\n",
                "[mcp_servers]",
            ),
            ("[mcp_servers]\nmdkg.command = \"x\"\n", "mdkg.command"),
            (
                "mcp_servers = { mdkg = { command = \"x\" } }\n",
                "mcp_servers = {",
            ),
            ("mcp_servers = { other = { command = \"y\" } }\n", "other"),
            ("mcp_servers = {}\n", "mcp_servers = {"),
            (
                "[mcp_servers.\"mdkg\"]\ncommand = \"x\"\n",
                "[mcp_servers.\"mdkg\"]",
            ),
            (
                "[mcp_servers.mdkg] # the graph server\ncommand = \"x\"\n",
                "# the graph server",
            ),
            (
                "[mcp_servers] # servers\nmdkg = { command = \"x\" }\n",
                "# servers",
            ),
            (
                "[ mcp_servers.mdkg ]\ncommand = \"x\"\n",
                "[ mcp_servers.mdkg ]",
            ),
            (
                "[mcp_servers.mdkg]\ncommand = \"x\"\n\n[mcp_servers.mdkg.env]\nA = \"1\"\n",
                "[mcp_servers.mdkg.env]",
            ),
            ("[mcp_servers.\"mdkg.dev\"]\ncommand = \"y\"\n", "mdkg.dev"),
            ("[mcp_servers.mdkg-dev]\ncommand = \"y\"\n", "mdkg-dev"),
            (
                "note = \"\"\"\nConfigure it like:\n[mcp_servers.mdkg]\ncommand = \"mdkg\"\n\"\"\"\n",
                "Configure it like:",
            ),
        ] {
            let r = root("spelling");
            fs::create_dir_all(r.join(".codex")).expect("d");
            fs::write(r.join(".codex/config.toml"), spelling).expect("w");
            install(&r, &DEFAULT_SERVER, false, None).expect(spelling);
            assert_eq!(
                codex_server(&r),
                ("mdkg".to_string(), vec!["mcp".to_string()]),
                "{spelling}"
            );
            let text = fs::read_to_string(r.join(".codex/config.toml")).expect("r");
            assert!(text.contains(kept), "{spelling} lost {kept:?}:\n{text}");
            let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
            assert_eq!(again.changes[1].action, Action::Unchanged, "{spelling}");
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn a_codex_config_that_cant_hold_the_server_is_refused_untouched() {
        for bad in [
            "[[mcp_servers]]\nname = \"x\"\n",
            "[[mcp_servers.mdkg]]\ncommand = \"x\"\n",
            "mcp_servers = \"none\"\n",
            "[mcp_servers]\nmdkg = \"x\"\n",
            "this isn't toml\n",
        ] {
            let r = root("badtoml");
            fs::create_dir_all(r.join(".codex")).expect("d");
            fs::write(r.join(".codex/config.toml"), bad).expect("w");
            let e = install(&r, &DEFAULT_SERVER, false, None).expect_err(bad);
            assert_eq!(e.code, CODE_CONFLICT, "{bad}");
            assert_eq!(e.path.as_deref(), Some(".codex/config.toml"));
            assert_eq!(
                fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
                bad
            );
            assert!(!r.join(".mcp.json").exists(), "nothing written: {bad}");
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn comments_after_the_codex_table_and_crlf_endings_are_kept() {
        let r = root("comments");
        fs::create_dir_all(r.join(".codex")).expect("d");
        fs::write(
            r.join(".codex/config.toml"),
            "[mcp_servers.mdkg]\r\ncommand = \"old\"\r\n\r\n# about other: keep!\r\n[mcp_servers.other]\r\ncommand = \"y\"\r\n",
        )
        .expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert_eq!(
            fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
            "[mcp_servers.mdkg]\r\ncommand = \"mdkg\"\r\nargs = [\"mcp\"]\r\n\r\n# about other: keep!\r\n[mcp_servers.other]\r\ncommand = \"y\"\r\n"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn an_agents_md_that_isnt_utf8_is_refused_untouched() {
        let r = root("latin1");
        fs::write(r.join("AGENTS.md"), b"It\x92s mine\n").expect("w");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("not utf-8");
        assert_eq!(e.code, CODE_CONFLICT);
        assert_eq!(fs::read(r.join("AGENTS.md")).expect("r"), b"It\x92s mine\n");
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_keeps_each_files_exec_bit_and_a_lost_one_is_repaired() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("mode");
        fs::create_dir_all(r.join(".mdkg/skills/build/scripts")).expect("d");
        // No `scripts` list: the exec bit comes from the file itself.
        fs::write(
            r.join(".mdkg/skills/build/SKILL.md"),
            "---\nname: build\n---\n",
        )
        .expect("w");
        for (name, from) in [
            ("check.sh", 0o755),
            ("other.sh", 0o775),
            ("notes.md", 0o664),
        ] {
            let file = r.join(".mdkg/skills/build/scripts").join(name);
            fs::write(&file, "echo\n").expect("w");
            fs::set_permissions(&file, fs::Permissions::from_mode(from)).expect("chmod");
        }
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        for m in [".claude", ".agents"] {
            let at = |f: &str| mode(&r.join(m).join("skills/build/scripts").join(f));
            assert_eq!(at("check.sh"), Some(0o755), "{m}");
            assert_eq!(at("other.sh"), Some(0o775), "{m}");
            assert_eq!(at("notes.md"), Some(0o664), "{m}");
        }
        let mirrored = r.join(".claude/skills/build/scripts/check.sh");
        fs::set_permissions(&mirrored, fs::Permissions::from_mode(0o644)).expect("chmod");
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(
            again
                .changes
                .iter()
                .any(|c| c.path == ".claude/skills/build/scripts/check.sh"
                    && c.action == Action::Updated)
        );
        assert_eq!(mode(&mirrored), Some(0o755));
        // The canonical file losing its exec bit takes it off the mirror.
        let canonical = r.join(".mdkg/skills/build/scripts/check.sh");
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o644)).expect("chmod");
        install(&r, &DEFAULT_SERVER, false, None).expect("third");
        assert_eq!(mode(&mirrored), Some(0o644));
        let _ = fs::remove_dir_all(r);
    }

    /// The planner's mode for each file of skill `build`, by origin: this
    /// repository's own skills keep the canonical exec bit; skills from
    /// elsewhere keep it only on the scripts their `scripts` list declares.
    #[cfg(unix)]
    #[test]
    fn skills_from_elsewhere_keep_exec_bits_only_on_declared_scripts() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("origin");
        let scripts = r.join(".mdkg/skills/build/scripts");
        fs::create_dir_all(&scripts).expect("d");
        fs::write(
            r.join(".mdkg/skills/build/SKILL.md"),
            "---\nname: build\nscripts: [scripts/check.sh]\n---\n",
        )
        .expect("w");
        for name in ["check.sh", "other.sh"] {
            fs::write(scripts.join(name), "echo\n").expect("w");
            fs::set_permissions(scripts.join(name), fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let planned = |origin| {
            let mut graph = skill_md::Graph::at(&r);
            let plan = skills(
                &r,
                &r,
                &mut Vec::new(),
                &[".claude/skills"],
                &mut graph,
                origin,
            )
            .expect("plan");
            let at = |f: &str| {
                let path = r.join(".claude/skills/build/scripts").join(f);
                plan.iter()
                    .find(|p| p.path == path)
                    .and_then(|p| match &p.op {
                        Op::Write(_, m) => *m,
                        _ => None,
                    })
            };
            (at("check.sh"), at("other.sh"))
        };
        assert_eq!(planned(skill_md::Origin::Own), (Some(0o755), Some(0o755)));
        assert_eq!(planned(skill_md::Origin::Other), (Some(0o755), Some(0o644)));
        let _ = fs::remove_dir_all(r);
    }

    /// A skill folder with its own `.git` (a clone, or a submodule's
    /// `.git` file) is another repository's code: install mirrors it with
    /// exec bits only on its declared scripts, while the repository's
    /// other skills keep the canonical mode.
    #[cfg(unix)]
    #[test]
    fn a_skill_that_is_its_own_repository_keeps_exec_bits_only_on_declared_scripts() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("nestedrepo");
        for (skill, git_dir) in [("cloned", true), ("submodule", false), ("own", false)] {
            let dir = r.join(".mdkg/skills").join(skill);
            fs::create_dir_all(dir.join("scripts")).expect("d");
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {skill}\nscripts: [scripts/check.sh]\n---\n"),
            )
            .expect("w");
            for name in ["check.sh", "other.sh"] {
                let f = dir.join("scripts").join(name);
                fs::write(&f, "echo\n").expect("w");
                fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).expect("chmod");
            }
            match (skill, git_dir) {
                (_, true) => fs::create_dir_all(dir.join(".git/hooks")).expect("git dir"),
                ("submodule", _) => fs::write(
                    dir.join(".git"),
                    "gitdir: ../../../.git/modules/submodule\n",
                )
                .expect("git file"),
                _ => {}
            }
        }
        for pass in ["fresh", "again"] {
            install(&r, &DEFAULT_SERVER, false, None).expect(pass);
            for m in [".agents/skills", ".claude/skills"] {
                let at =
                    |skill: &str, f: &str| mode(&r.join(m).join(skill).join("scripts").join(f));
                for skill in ["cloned", "submodule"] {
                    assert_eq!(at(skill, "check.sh"), Some(0o755), "{pass} {m} {skill}");
                    assert_eq!(at(skill, "other.sh"), Some(0o644), "{pass} {m} {skill}");
                    assert!(!r.join(m).join(skill).join(".git").exists());
                }
                assert_eq!(at("own", "check.sh"), Some(0o755), "{pass} {m}");
                assert_eq!(at("own", "other.sh"), Some(0o755), "{pass} {m}");
            }
        }
        let _ = fs::remove_dir_all(r);
    }

    const PROJECTED: &str = "---\nname: s\ndescription: d\ninvocation: explicit\n\
                             x-claude.allowed_tools: Read\nx-codex.short_description: S\n---\nBody\n";

    #[test]
    fn each_mirror_gets_skill_md_in_its_harness_keys_and_settles() {
        let r = root("project");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/skills/s/SKILL.md"), PROJECTED).expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let read = |m: &str| fs::read_to_string(r.join(m).join("s/SKILL.md")).expect("r");
        assert_eq!(
            read(".claude/skills"),
            "---\nname: s\ndescription: d\ndisable-model-invocation: true\n\
             allowed-tools: Read\n---\nBody\n"
        );
        assert_eq!(
            read(".agents/skills"),
            "---\nname: s\ndescription: d\nshort-description: S\n---\nBody\n"
        );
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(again.changes.iter().all(|c| c.action == Action::Unchanged));
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_joined_mirror_gets_one_skill_md_with_every_harness_key() {
        let r = root("projectjoined");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/skills/s/SKILL.md"), PROJECTED).expect("w");
        fs::create_dir_all(r.join(".agents/skills")).expect("d");
        fs::create_dir_all(r.join(".claude")).expect("d");
        std::os::unix::fs::symlink("../.agents/skills", r.join(".claude/skills")).expect("link");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert_eq!(
            fs::read_to_string(r.join(".agents/skills/s/SKILL.md")).expect("r"),
            "---\nname: s\ndescription: d\ndisable-model-invocation: true\n\
             allowed-tools: Read\nshort-description: S\n---\nBody\n"
        );
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(again.changes.iter().all(|c| c.action == Action::Unchanged));
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_stale_mirror_file_is_reported_as_removed() {
        let r = root("removed");
        fs::create_dir_all(r.join(".mdkg/skills/s")).expect("d");
        fs::write(r.join(".mdkg/skills/s/SKILL.md"), "x").expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        fs::write(r.join(".claude/skills/s/notes.md"), "old").expect("w");
        let dry = install(&r, &DEFAULT_SERVER, true, None).expect("dry");
        assert!(
            dry.changes
                .iter()
                .any(|c| c.path == ".claude/skills/s/notes.md" && c.action == Action::Removed)
        );
        assert!(
            r.join(".claude/skills/s/notes.md").exists(),
            "a dry run removes nothing"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn an_agents_md_symlinked_to_claude_md_gets_the_right_note() {
        let r = root("symlink");
        fs::write(r.join("CLAUDE.md"), "# Mine\n").expect("w");
        std::os::unix::fs::symlink("CLAUDE.md", r.join("AGENTS.md")).expect("link");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("one file through a link"))
        );
        assert!(!report.notes.iter().any(|n| n.contains("can go")));
        assert!(
            fs::read_to_string(r.join("CLAUDE.md"))
                .expect("r")
                .contains(BLOCK_START)
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn the_users_other_keys_on_the_mdkg_entry_are_kept() {
        let r = root("entry");
        fs::write(
            r.join(".mcp.json"),
            serde_json::json!({"mcpServers": {"mdkg": {
                "command": "/opt/mdkg",
                "env": {(mdkg_ops::caller::ACTOR_ENV): "me"},
            }}})
            .to_string(),
        )
        .expect("w");
        fs::write(
            r.join("opencode.json"),
            r#"{"mcp": {"mdkg": {"type": "local", "command": ["x"], "enabled": false, "environment": {"A": "1"}}}}"#,
        )
        .expect("w");
        fs::create_dir_all(r.join(".codex")).expect("d");
        fs::write(
            r.join(".codex/config.toml"),
            "[mcp_servers.mdkg]\ncommand = \"old\"\nstartup_timeout_sec = 30\nenv = { A = \"1\" }\n",
        )
        .expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let mcp: Value =
            serde_json::from_str(&fs::read_to_string(r.join(".mcp.json")).expect("r")).expect("j");
        assert_eq!(mcp["mcpServers"]["mdkg"]["command"], "mdkg");
        assert_eq!(
            mcp["mcpServers"]["mdkg"]["env"][mdkg_ops::caller::ACTOR_ENV],
            "me"
        );
        let oc: Value =
            serde_json::from_str(&fs::read_to_string(r.join("opencode.json")).expect("r"))
                .expect("j");
        assert_eq!(oc["mcp"]["mdkg"]["enabled"], false);
        assert_eq!(oc["mcp"]["mdkg"]["environment"]["A"], "1");
        assert_eq!(oc["mcp"]["mdkg"]["command"], json!(["mdkg", "mcp"]));
        assert_eq!(
            fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
            "[mcp_servers.mdkg]\ncommand = \"mdkg\"\nstartup_timeout_sec = 30\nenv = { A = \"1\" }\nargs = [\"mcp\"]\n"
        );
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(again.changes.iter().all(|c| c.action == Action::Unchanged));
        let _ = fs::remove_dir_all(r);
    }

    /// MCPACTOR R3: a server with an actor sets `MDKG_ACTOR` in each
    /// entry's environment, a sub-table or inline as the file has it, and
    /// keeps the user's other variables; a second run changes nothing. An
    /// `env` that isn't a table is refused only when an actor must go in it.
    #[test]
    fn an_actor_goes_in_each_entrys_environment_beside_the_users() {
        let alice = Server {
            actor: Some("alice"),
            ..DEFAULT_SERVER
        };
        for codex in [
            "[mcp_servers.mdkg]\ncommand = \"mdkg\"\nargs = [\"mcp\"]\n\n[mcp_servers.mdkg.env]\nA = \"1\"\n",
            "[mcp_servers.mdkg]\ncommand = \"mdkg\"\nargs = [\"mcp\"]\nenv = { A = \"1\", MDKG_ACTOR = \"bob\" }\n",
        ] {
            let r = root("actor");
            fs::write(
                r.join(".mcp.json"),
                json!({"mcpServers": {"mdkg": {"env": {"A": "1"}}}}).to_string(),
            )
            .expect("w");
            fs::write(
                r.join("opencode.json"),
                json!({"mcp": {"mdkg": {"environment": {"A": "1"}}}}).to_string(),
            )
            .expect("w");
            fs::create_dir_all(r.join(".codex")).expect("d");
            fs::write(r.join(".codex/config.toml"), codex).expect("w");
            install(&r, &alice, false, None).expect("install");
            let read = |p: &str| -> Value {
                serde_json::from_str(&fs::read_to_string(r.join(p)).expect("r")).expect("j")
            };
            let both = json!({"A": "1", (mdkg_ops::caller::ACTOR_ENV): "alice"});
            assert_eq!(read(".mcp.json")["mcpServers"]["mdkg"]["env"], both);
            assert_eq!(read("opencode.json")["mcp"]["mdkg"]["environment"], both);
            let doc: toml_edit::DocumentMut = fs::read_to_string(r.join(".codex/config.toml"))
                .expect("r")
                .parse()
                .expect("toml");
            let env = doc["mcp_servers"]["mdkg"]["env"]
                .as_table_like()
                .expect("env");
            assert_eq!(env.get("A").and_then(|v| v.as_str()), Some("1"));
            assert_eq!(
                env.get(mdkg_ops::caller::ACTOR_ENV)
                    .and_then(|v| v.as_str()),
                Some("alice")
            );
            let again = install(&r, &alice, false, None).expect("again");
            assert!(again.changes.iter().all(|c| c.action == Action::Unchanged));
            let _ = fs::remove_dir_all(r);
        }
        let r = root("actor-env");
        fs::create_dir_all(r.join(".codex")).expect("d");
        let odd = "[mcp_servers.mdkg]\ncommand = \"mdkg\"\nargs = [\"mcp\"]\nenv = \"x\"\n";
        fs::write(r.join(".codex/config.toml"), odd).expect("w");
        fs::write(
            r.join(".mcp.json"),
            json!({"mcpServers": {"mdkg": {"env": "x"}}}).to_string(),
        )
        .expect("w");
        assert!(install(&r, &alice, false, None).is_err());
        install(&r, &DEFAULT_SERVER, false, None).expect("no actor, env kept");
        assert_eq!(
            fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
            odd
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_file_and_a_folder_can_trade_places_in_a_mirror() {
        let r = root("clash");
        skill(&r, &[("reference", "a file")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        skill(&r, &[("reference/a.md", "now a folder")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("file to folder");
        assert_eq!(
            fs::read_to_string(r.join(".agents/skills/s/reference/a.md")).expect("r"),
            "now a folder"
        );
        skill(&r, &[("reference", "a file again")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("folder to file");
        assert_eq!(
            fs::read_to_string(r.join(".claude/skills/s/reference")).expect("r"),
            "a file again"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_mirrored_file_can_still_be_updated() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("readonly");
        skill(&r, &[("data.txt", "one")]);
        let src = r.join(".mdkg/skills/s/data.txt");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o444)).expect("chmod");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o644)).expect("chmod");
        fs::write(&src, "two").expect("w");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o444)).expect("chmod");
        install(&r, &DEFAULT_SERVER, false, None).expect("update");
        let m = r.join(".agents/skills/s/data.txt");
        assert_eq!(fs::read_to_string(&m).expect("r"), "two");
        assert_eq!(mode(&m), Some(0o444));
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn mirrors_that_are_one_folder_dont_trip_over_each_other() {
        let r = root("shared");
        skill(&r, &[("notes.md", "n")]);
        fs::create_dir_all(r.join(".agents/skills")).expect("d");
        fs::create_dir_all(r.join(".claude")).expect("d");
        std::os::unix::fs::symlink("../.agents/skills", r.join(".claude/skills")).expect("link");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        skill(&r, &[]);
        install(&r, &DEFAULT_SERVER, false, None).expect("stale removed once");
        assert!(!r.join(".agents/skills/s/notes.md").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_crlf_agents_md_keeps_crlf_and_settles() {
        let r = root("crlf");
        fs::write(r.join("AGENTS.md"), "# Mine\r\n\r\nKeep.\r\n").expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let text = fs::read_to_string(r.join("AGENTS.md")).expect("r");
        assert!(
            !text.replace("\r\n", "").contains('\n'),
            "only CRLF endings"
        );
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(again.changes.iter().all(|c| c.action == Action::Unchanged));
        let _ = fs::remove_dir_all(r);
    }

    /// Nothing the installer stages is left behind.
    fn no_leftovers(r: &Path) {
        let mut stack = vec![r.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).expect("read").flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                assert!(
                    !name.starts_with(".mdkg-install-"),
                    "left {}",
                    e.path().display()
                );
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(e.path());
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_agents_md_link_is_refused_before_anything_is_written() {
        let r = root("dangling");
        std::os::unix::fs::symlink("CLAUDE.md", r.join("AGENTS.md")).expect("link");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("dangling");
        assert_eq!(
            (e.code.as_str(), e.path.as_deref()),
            (CODE_CONFLICT, Some("AGENTS.md"))
        );
        assert!(
            e.message
                .contains("a link to CLAUDE.md, which doesn't exist")
        );
        assert!(
            e.hint
                .as_deref()
                .is_some_and(|h| h.contains("replace the link AGENTS.md with a file"))
        );
        assert!(!r.join(".mcp.json").exists() && !r.join("CLAUDE.md").exists());
        assert!(
            install(&r, &DEFAULT_SERVER, true, None).is_err(),
            "the dry run says so too"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_folder_linked_outside_the_project_is_refused() {
        let r = root("outside");
        let elsewhere = root("elsewhere");
        fs::write(elsewhere.join("mine.md"), "not the project's").expect("w");
        skill(&r, &[("notes.md", "n")]);
        fs::create_dir_all(r.join(".claude/skills")).expect("d");
        std::os::unix::fs::symlink(&elsewhere, r.join(".claude/skills/s")).expect("link");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("outside");
        assert_eq!(e.code, CODE_CONFLICT);
        assert_eq!(
            fs::read_to_string(elsewhere.join("mine.md")).expect("r"),
            "not the project's"
        );
        assert!(!r.join(".mcp.json").exists());
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(elsewhere);
    }

    #[cfg(unix)]
    #[test]
    fn staged_files_are_private_and_never_left_behind() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("staged");
        fs::write(r.join(".mcp.json"), r#"{"mcpServers": {}}"#).expect("w");
        fs::set_permissions(r.join(".mcp.json"), fs::Permissions::from_mode(0o600)).expect("chmod");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        no_leftovers(&r);
        assert_eq!(
            mode(&r.join(".mcp.json")),
            Some(0o600),
            "the user's mode is kept"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_users_file_with_other_hard_links_is_refused_untouched() {
        let r = root("hardlink");
        let outside = root("outside-hl");
        fs::write(outside.join("AGENTS.md"), "# Shared template\n").expect("w");
        fs::hard_link(outside.join("AGENTS.md"), r.join("AGENTS.md")).expect("link");
        for dry in [true, false] {
            let e = install(&r, &DEFAULT_SERVER, dry, None).expect_err("hard link");
            assert_eq!(
                (e.code.as_str(), e.path.as_deref()),
                (CODE_CONFLICT, Some("AGENTS.md"))
            );
            assert!(e.hint.as_deref().is_some_and(|h| h.contains("plain copy")));
        }
        assert_eq!(
            fs::read_to_string(outside.join("AGENTS.md")).expect("r"),
            "# Shared template\n"
        );
        assert!(!r.join(".mcp.json").exists());
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(outside);
    }

    #[test]
    fn a_case_only_rename_keeps_the_mirrors_copy() {
        let r = root("case");
        skill(&r, &[("Reference.md", "same")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        skill(&r, &[("reference.md", "same")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("rename");
        assert_eq!(
            fs::read_to_string(r.join(".agents/skills/s/reference.md")).expect("kept"),
            "same"
        );
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(
            again.changes.iter().all(|c| c.action == Action::Unchanged),
            "{:?}",
            actions(&again)
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_mirror_file_is_refused_before_anything_is_written() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("unreadable");
        skill(&r, &[("data.txt", "one")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        fs::remove_file(r.join(".mcp.json")).expect("rm");
        skill(&r, &[("data.txt", "two")]);
        let locked = r.join(".agents/skills/s/data.txt");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("unreadable");
        assert_eq!(e.code, CODE_READ);
        assert!(!r.join(".mcp.json").exists(), "nothing written");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).expect("chmod");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_remote_mdkg_entry_is_refused_by_name() {
        for (file, text) in [
            (
                ".mcp.json",
                r#"{"mcpServers": {"mdkg": {"type": "http", "url": "https://x"}}}"#,
            ),
            (
                "opencode.json",
                r#"{"mcp": {"mdkg": {"type": "remote", "url": "https://x"}}}"#,
            ),
            (
                ".codex/config.toml",
                "[mcp_servers.mdkg]\nurl = \"https://x\"\n",
            ),
        ] {
            let r = root("remote");
            let path = r.join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("d");
            fs::write(&path, text).expect("w");
            let e = install(&r, &DEFAULT_SERVER, false, None).expect_err(file);
            assert_eq!(e.code, CODE_CONFLICT, "{file}");
            assert!(e.message.contains("remote server"), "{file}: {}", e.message);
            assert!(
                e.hint
                    .as_deref()
                    .is_some_and(|h| h.contains("rename that entry"))
            );
            assert_eq!(fs::read_to_string(&path).expect("r"), text);
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn comments_on_the_codex_lines_survive_and_a_correct_config_stays_byte_for_byte() {
        let r = root("decor");
        fs::create_dir_all(r.join(".codex")).expect("d");
        fs::write(
            r.join(".codex/config.toml"),
            "[mcp_servers.mdkg]\ncommand    = \"old\"   # aligned\nargs = [\"x\"] # after\n",
        )
        .expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert_eq!(
            fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
            "[mcp_servers.mdkg]\ncommand    = \"mdkg\"   # aligned\nargs = [\"mcp\"] # after\n"
        );
        // Already right, in a layout toml_edit wouldn't reproduce: untouched.
        let odd = "\u{feff}[mcp_servers.mdkg]\ncommand = 'mdkg'\nargs = [ \"mcp\" ]";
        fs::write(r.join(".codex/config.toml"), odd).expect("w");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert_eq!(report.changes[1].action, Action::Unchanged);
        assert_eq!(
            fs::read_to_string(r.join(".codex/config.toml")).expect("r"),
            odd
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn comments_that_end_the_codex_file_stay_above_the_new_table() {
        let r = root("trailing");
        fs::create_dir_all(r.join(".codex")).expect("d");
        fs::write(
            r.join(".codex/config.toml"),
            "[mcp_servers.other]\ncommand = \"y\"\n# args = [\"--debug\"]\n",
        )
        .expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let text = fs::read_to_string(r.join(".codex/config.toml")).expect("r");
        let comment = text.find("# args").expect("kept");
        let table = text.find("[mcp_servers.mdkg]").expect("added");
        assert!(comment < table, "{text}");
        assert_eq!(
            codex_server(&r),
            ("mdkg".to_string(), vec!["mcp".to_string()])
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_case_only_folder_rename_settles() {
        let r = root("casedir");
        skill(&r, &[("Dir/a.md", "same"), ("Dir/b.md", "two")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        skill(&r, &[("dir/a.md", "same"), ("dir/b.md", "two")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("rename");
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(
            again.changes.iter().all(|c| c.action == Action::Unchanged),
            "{:?}",
            actions(&again)
        );
        let names: Vec<String> = fs::read_dir(r.join(".agents/skills/s"))
            .expect("read")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.contains(&"dir".to_string()) && !names.contains(&"Dir".to_string()),
            "{names:?}"
        );
        assert_eq!(
            fs::read_to_string(r.join(".agents/skills/s/dir/b.md")).expect("r"),
            "two"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_linked_mirror_file_is_install_s_own_and_settles() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("linkedmode");
        skill(&r, &[("run.sh", "echo")]);
        fs::write(
            r.join(".mdkg/skills/s/SKILL.md"),
            "---\nname: s\nscripts: [run.sh]\n---\n",
        )
        .expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let a = r.join(".agents/skills/s/run.sh");
        let c = r.join(".claude/skills/s/run.sh");
        fs::remove_file(&c).expect("rm");
        fs::hard_link(&a, &c).expect("link");
        fs::set_permissions(
            r.join(".mdkg/skills/s/run.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        install(&r, &DEFAULT_SERVER, false, None).expect("mode");
        assert_eq!((mode(&a), mode(&c)), (Some(0o755), Some(0o755)));
        assert!(
            !same_file(&a, &c),
            "replaced by rename, not written in place"
        );
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(
            again.changes.iter().all(|c| c.action == Action::Unchanged),
            "{:?}",
            actions(&again)
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_install_cant_write_is_refused_with_nothing_changed() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("rootro");
        skill(&r, &[("a.md", "one"), ("old.md", "old")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        fs::write(r.join(".mdkg/skills/s/a.md"), "two").expect("w");
        fs::remove_file(r.join(".mdkg/skills/s/old.md")).expect("rm");
        fs::set_permissions(&r, fs::Permissions::from_mode(0o555)).expect("chmod");
        // Root (uid 0) can still write the folder; then there's nothing to
        // test.
        let writable = fs::write(r.join("probe"), "").is_ok();
        let result = install(&r, &DEFAULT_SERVER, false, None);
        fs::set_permissions(&r, fs::Permissions::from_mode(0o755)).expect("chmod");
        if !writable {
            let e = result.expect_err("a root it can't write");
            assert_eq!(e.code, CODE_WRITE);
            assert_eq!(e.path.as_deref(), Some("."));
            for m in [".agents", ".claude"] {
                let s = r.join(m).join("skills/s");
                assert_eq!(fs::read_to_string(s.join("a.md")).expect("r"), "one");
                assert!(s.join("old.md").exists(), "the removal waits too");
            }
            no_leftovers(&r);
        }
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_new_codex_table_goes_after_every_other_table() {
        let r = root("codexlast");
        fs::create_dir_all(r.join(".codex")).expect("mkdir");
        let before = "[mcp_servers.other]\ncommand = \"x\"\n\n[sandbox_workspace_write]\n\
                      network_access = false\n# writable_roots = [\"/tmp\"]\n";
        fs::write(r.join(".codex/config.toml"), before).expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let after = fs::read_to_string(r.join(".codex/config.toml")).expect("r");
        assert!(after.starts_with(before.trim_end()), "{after}");
        assert!(after.trim_end().ends_with(']'), "{after}");
        assert!(
            after.find("[mcp_servers.mdkg]") > after.find("# writable_roots"),
            "{after}"
        );
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(again.changes.iter().all(|c| c.action == Action::Unchanged));
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_hard_linked_file_names_that_file_and_an_unchanged_one_is_fine() {
        let r = root("linkhl");
        let outside = root("outside-linkhl");
        fs::write(outside.join("t.md"), "# Template\n").expect("w");
        fs::hard_link(outside.join("t.md"), r.join("CLAUDE.md")).expect("link");
        std::os::unix::fs::symlink("CLAUDE.md", r.join("AGENTS.md")).expect("symlink");
        let e = install(&r, &DEFAULT_SERVER, true, None).expect_err("hard link behind a link");
        assert!(e.message.contains("leads to CLAUDE.md"), "{}", e.message);
        assert!(
            e.hint
                .as_deref()
                .is_some_and(|h| h.contains("replace CLAUDE.md"))
        );
        // Once the file is right, its other names don't matter: nothing is
        // written.
        fs::remove_file(r.join("AGENTS.md")).expect("rm");
        fs::remove_file(r.join("CLAUDE.md")).expect("rm");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        fs::hard_link(r.join("AGENTS.md"), outside.join("copy.md")).expect("link");
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("unchanged");
        assert!(again.changes.iter().all(|c| c.action == Action::Unchanged));
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_linked_to_the_other_mirror_can_drop_a_folder() {
        let r = root("linkedmirror");
        skill(&r, &[("ref/a.md", "a")]);
        fs::create_dir_all(r.join(".agents/skills")).expect("mkdir");
        fs::create_dir_all(r.join(".claude")).expect("mkdir");
        std::os::unix::fs::symlink(r.join(".agents/skills"), r.join(".claude/skills"))
            .expect("link");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        // The folder `ref/` becomes a file `ref`.
        fs::remove_dir_all(r.join(".mdkg/skills/s/ref")).expect("rm");
        fs::write(r.join(".mdkg/skills/s/ref"), "now a file").expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("a folder's removal isn't a hard link");
        assert_eq!(
            fs::read_to_string(r.join(".agents/skills/s/ref")).expect("r"),
            "now a file"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_root_linked_anywhere_but_the_other_mirror_is_refused() {
        // Before the audit (2026-10-22) any folder in the project would do.
        let r = root("linkedshared");
        skill(&r, &[("a.md", "a")]);
        fs::create_dir_all(r.join("shared")).expect("mkdir");
        fs::create_dir_all(r.join(".claude")).expect("mkdir");
        std::os::unix::fs::symlink("../shared", r.join(".claude/skills")).expect("link");
        for dry in [true, false] {
            let e = install(&r, &DEFAULT_SERVER, dry, None).expect_err("linked root");
            assert!(
                e.message.contains("under the link .claude/skills"),
                "{}",
                e.message
            );
            assert!(
                e.hint
                    .as_deref()
                    .is_some_and(|h| h.contains("replace the link .claude/skills"))
            );
        }
        assert!(fs::read_dir(r.join("shared")).expect("r").next().is_none());
        assert!(!r.join(".mcp.json").exists());
        let _ = fs::remove_dir_all(r);
    }

    /// Every file under `d`, with its bytes.
    fn contents(d: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        files_under(d, false)
            .into_iter()
            .map(|f| {
                let bytes = fs::read(d.join(&f)).expect("r");
                (f, bytes)
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_for_a_link_after_the_checks_gets_no_write() {
        // A path-check race: install checked every path, then a running
        // agent swapped a folder for a link before the writes. Each folder
        // install writes or removes in, in turn, linked outside the project
        // and (in a mirror, where no link is followed) to docs/ inside it.
        let swaps = [
            (".claude", false),
            (".claude/skills", false),
            (".claude/skills/s", false),
            (".codex", false),
            (".claude", true),
            (".claude/skills/s", true),
        ];
        for (folder, inside) in swaps {
            let r = root("race");
            let outside = root("race-outside");
            let target = if inside {
                r.join("docs")
            } else {
                outside.clone()
            };
            fs::create_dir_all(&target).expect("mkdir");
            fs::write(target.join("old.md"), "the user's own").expect("w");
            let before = contents(&target);
            skill(&r, &[("notes.md", "one")]);
            install(&r, &DEFAULT_SERVER, false, None).expect("install");
            // A mirror file to update, a stale one to remove, and a config
            // to update.
            skill(&r, &[("notes.md", "two")]);
            fs::write(r.join(".claude/skills/s/old.md"), "stale").expect("w");
            fs::write(r.join(".codex/config.toml"), "# mine\n").expect("w");
            let (at, to) = (r.join(folder), target.clone());
            on_apply(move || {
                fs::remove_dir_all(&at).expect("rm");
                std::os::unix::fs::symlink(&to, &at).expect("ln");
            });
            install(&r, &DEFAULT_SERVER, false, None).expect_err("swapped");
            assert_eq!(contents(&target), before, "{folder} {inside}");
            no_leftovers(&r);
            let _ = fs::remove_dir_all(r);
            let _ = fs::remove_dir_all(outside);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_swapped_for_a_link_after_the_checks_is_never_written_through() {
        let r = root("racefile");
        let outside = root("racefile-outside");
        fs::write(outside.join("rc"), "export PATH\n").expect("w");
        fs::write(r.join("AGENTS.md"), "# Mine\n").expect("w");
        let (at, to) = (r.join("AGENTS.md"), outside.join("rc"));
        on_apply(move || {
            fs::remove_file(&at).expect("rm");
            std::os::unix::fs::symlink(&to, &at).expect("ln");
        });
        install(&r, &DEFAULT_SERVER, false, None).expect_err("swapped");
        assert_eq!(
            fs::read_to_string(outside.join("rc")).expect("r"),
            "export PATH\n"
        );
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_read_at_plan_time_then_swapped_for_a_file_gets_no_write() {
        // Review of d0a0f84, probe A: AGENTS.md links to a private file when
        // install reads it, and is a plain file when it writes. The private
        // file's content must not land in the plain AGENTS.md. (A link to a
        // .env is refused before this: see
        // a_config_file_linked_to_a_secret_is_refused.)
        let r = root("swap-a");
        fs::write(r.join("private.md"), "my private notes\n").expect("w");
        std::os::unix::fs::symlink("private.md", r.join("AGENTS.md")).expect("ln");
        let at = r.join("AGENTS.md");
        on_apply(move || {
            fs::remove_file(&at).expect("rm");
            fs::write(&at, "plain\n").expect("w");
        });
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("swapped");
        assert!(e.message.contains("leads somewhere else"), "{}", e.message);
        assert_eq!(
            fs::read_to_string(r.join("AGENTS.md")).expect("r"),
            "plain\n"
        );
        assert_eq!(
            fs::read_to_string(r.join("private.md")).expect("r"),
            "my private notes\n"
        );
        no_leftovers(&r);
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_source_swapped_for_a_link_after_its_skills_are_listed_is_refused() {
        // Review of 08ff0f9: `.mdkg/skills` became a link to the user's
        // `.env` folder after the names were listed, and `.env/prod/db.txt`
        // was mirrored, where nothing marks it secret any more.
        let r = root("r3names");
        fs::create_dir_all(r.join(".env/prod")).expect("d");
        fs::write(r.join(".env/prod/db.txt"), "DB_PASSWORD=hunter2\n").expect("w");
        fs::write(r.join(".env/prod/SKILL.md"), "x").expect("w");
        skill(&r, &[("db.txt", "decoy")]);
        fs::rename(r.join(".mdkg/skills/s"), r.join(".mdkg/skills/prod")).expect("mv");
        let (src, moved) = (r.join(".mdkg/skills"), r.join("skills-moved"));
        on("names", move || {
            fs::rename(&src, &moved).expect("mv");
            std::os::unix::fs::symlink("../.env", &src).expect("ln");
        });
        // Refused while its files are listed by handle, or once they are,
        // when the path no longer leads where the listing was.
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("swapped source");
        assert!(e.message.contains(".mdkg/skills"), "{}", e.message);
        for m in [".agents/skills/prod/db.txt", ".claude/skills/prod/db.txt"] {
            assert!(!r.join(m).exists(), "{m}");
        }
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_source_swapped_for_a_link_once_its_files_are_listed_is_refused() {
        let r = root("r3listed");
        fs::create_dir_all(r.join("elsewhere/s")).expect("d");
        fs::write(r.join("elsewhere/s/SKILL.md"), "other").expect("w");
        skill(&r, &[("a.md", "a")]);
        let (src, moved) = (r.join(".mdkg/skills"), r.join("skills-moved"));
        on("listed", move || {
            fs::rename(&src, &moved).expect("mv");
            std::os::unix::fs::symlink("../elsewhere", &src).expect("ln");
        });
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("swapped source");
        assert!(
            e.message.contains("changed while install listed it"),
            "{}",
            e.message
        );
        assert!(!r.join(".agents").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_source_inside_a_secret_folder_is_never_mirrored() {
        // `.mdkg` itself a link into the user's `.env` folder: the source is
        // in the project, and every file in it is a secret.
        let r = root("r3envsource");
        fs::create_dir_all(r.join(".env/mdkg/skills/prod")).expect("d");
        fs::write(r.join(".env/mdkg/skills/prod/SKILL.md"), "x").expect("w");
        fs::write(
            r.join(".env/mdkg/skills/prod/db.txt"),
            "DB_PASSWORD=hunter2\n",
        )
        .expect("w");
        std::os::unix::fs::symlink(".env/mdkg", r.join(".mdkg")).expect("ln");
        // Skipped with a note, not refused (round 4 of the review).
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        // Its SKILL.md is a secret too, so the whole skill is skipped.
        let skipped = ".mdkg/skills/prod/SKILL.md is a secret file, so the skill isn't mirrored \
                       (an earlier copy of it, or of any secret file in it, is removed; undo \
                       puts it back).";
        assert!(
            report.notes.iter().any(|n| n == skipped),
            "{:?}",
            report.notes
        );
        for m in [".agents/skills", ".claude/skills"] {
            assert!(!r.join(m).join("prod").exists(), "{m}");
        }
        let _ = fs::remove_dir_all(r);
    }

    /// Round 6: a skill mirrored while its source was plain, then moved into
    /// `.env/`: the skipped skill's earlier copies of its now-secret files
    /// are removed, not kept under names that don't mark them.
    #[cfg(unix)]
    #[test]
    fn a_skipped_skill_loses_its_earlier_copies_of_secret_files() {
        let r = root("r6envmoved");
        fs::create_dir_all(r.join(".mdkg/skills/prod")).expect("d");
        fs::write(r.join(".mdkg/skills/prod/SKILL.md"), "x").expect("w");
        fs::write(r.join(".mdkg/skills/prod/db.txt"), "DB_PASSWORD=hunter2\n").expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(r.join(".claude/skills/prod/db.txt").is_file());
        fs::create_dir_all(r.join(".env")).expect("d");
        fs::rename(r.join(".mdkg"), r.join(".env/mdkg")).expect("mv");
        std::os::unix::fs::symlink(".env/mdkg", r.join(".mdkg")).expect("ln");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        for m in [".agents/skills", ".claude/skills"] {
            for f in ["db.txt", "SKILL.md"] {
                assert!(!r.join(m).join("prod").join(f).exists(), "{m}/prod/{f}");
            }
        }
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_config_file_linked_to_a_case_alias_of_another_is_refused() {
        // Codex's pass on 13b3e6e: on APFS `OPENCODE.JSON` is opencode.json,
        // so both writes replaced one file.
        let r = root("r4case");
        fs::write(r.join("OPENCODE.JSON"), "{}\n").expect("w");
        if !r.join("opencode.json").exists() {
            // A case-sensitive disk: two files, nothing to refuse.
            let _ = fs::remove_dir_all(r);
            return;
        }
        std::os::unix::fs::symlink("OPENCODE.JSON", r.join("AGENTS.md")).expect("ln");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("one file");
        assert!(
            e.message.contains("leads to the same file as"),
            "{}",
            e.message
        );
        assert_eq!(
            fs::read_to_string(r.join("OPENCODE.JSON")).expect("r"),
            "{}\n"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_source_that_is_a_repository_or_has_an_unreadable_folder_still_installs() {
        // Review of 13b3e6e: `git init .mdkg/skills`, or a folder install
        // can't list, refused the whole install.
        use std::os::unix::fs::PermissionsExt;
        let r = root("r4git");
        skill(&r, &[("a.md", "a")]);
        fs::create_dir_all(r.join(".mdkg/skills/.GIT/objects")).expect("d");
        fs::write(r.join(".mdkg/skills/.GIT/SKILL.md"), "not a skill").expect("w");
        let locked = r.join(".mdkg/skills/private");
        fs::create_dir_all(&locked).expect("d");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        let report = install(&r, &DEFAULT_SERVER, false, None);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod");
        let report = report.expect("install");
        assert!(r.join(".agents/skills/s/a.md").is_file());
        assert!(!r.join(".agents/skills/.GIT").exists());
        // Root reads anything: the note only shows for others.
        if fs::read_dir(&locked).is_ok() {
            let _ = fs::remove_dir_all(r);
            return;
        }
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.starts_with(".mdkg/skills/private can't be read")),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_skill_nested_too_deep_is_refused_quickly() {
        // Review of 13b3e6e: 3000 levels walked for minutes, holding every
        // agent's turn.
        let r = root("r4deep");
        skill(&r, &[]);
        let mut d = r.join(".mdkg/skills/s");
        for _ in 0..(MAX_SKILL_DEPTH + 2) {
            d.push("d");
        }
        fs::create_dir_all(&d).expect("d");
        fs::write(d.join("x.md"), "x").expect("w");
        let started = std::time::Instant::now();
        let e = install(&r, &DEFAULT_SERVER, true, None).expect_err("too deep");
        assert!(e.message.contains("more than 64 deep"), "{}", e.message);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_hard_linked_skill_file_is_skipped_with_a_note() {
        // Review of 13b3e6e: `ln .env .mdkg/skills/demo/notes.txt` mirrored
        // the secret.
        let r = root("r4hard");
        fs::write(r.join(".env"), "API_KEY=sk-test-r4\n").expect("w");
        skill(&r, &[("a.md", "a")]);
        fs::hard_link(r.join(".env"), r.join(".mdkg/skills/s/notes.txt")).expect("ln");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(r.join(".agents/skills/s/a.md").is_file());
        for m in [".agents/skills", ".claude/skills"] {
            assert!(!r.join(m).join("s/notes.txt").exists(), "{m}");
        }
        assert!(
            report.notes.iter().any(|n| n.starts_with(
                ".mdkg/skills/s/notes.txt has other hard links (one could be a secret)"
            )),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_secret_skill_file_is_skipped_with_a_note_and_the_rest_installs() {
        // Round 4 of the review: skipped, not refused.
        let r = root("r4secret");
        skill(&r, &[("a.md", "a"), (".env", "API_KEY=sk-test-r4\n")]);
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(r.join(".agents/skills/s/a.md").is_file());
        assert!(!r.join(".agents/skills/s/.env").exists());
        assert!(
            report.notes.contains(
                &".mdkg/skills/s/.env is a secret file, so it isn't mirrored (an earlier copy \
                  is removed; undo puts it back)."
                    .to_string()
            ),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_hard_linked_snapshot_of_the_source_leaves_the_mirrors_alone() {
        // Review of 2d679cd: after `cp -al .mdkg snapshot`, install mirrored
        // each skill without its SKILL.md and removed every mirrored file.
        let r = root("r5snapshot");
        skill(&r, &[("a.md", "a")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let before = contents(&r.join(".agents/skills"));
        let snap = r.join("snapshot");
        fs::create_dir_all(&snap).expect("d");
        for f in ["SKILL.md", "a.md"] {
            fs::hard_link(r.join(".mdkg/skills/s").join(f), snap.join(f)).expect("ln");
        }
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert_eq!(contents(&r.join(".agents/skills")), before);
        assert_eq!(contents(&r.join(".claude/skills")), before);
        assert!(
            report.notes.iter().any(|n| n.starts_with(
                ".mdkg/skills/s/SKILL.md has other hard links (one could be a secret), so the \
                 skill isn't mirrored"
            )),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_skill_file_that_gains_a_hard_link_keeps_its_mirror_copy() {
        let r = root("r5onelink");
        skill(&r, &[("a.md", "a"), ("b.md", "b")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        fs::hard_link(r.join(".mdkg/skills/s/b.md"), r.join("b-copy.md")).expect("ln");
        fs::write(r.join(".mdkg/skills/s/a.md"), "a2").expect("w");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        for m in [".agents/skills", ".claude/skills"] {
            assert_eq!(
                fs::read_to_string(r.join(m).join("s/a.md")).expect("r"),
                "a2"
            );
            assert_eq!(
                fs::read_to_string(r.join(m).join("s/b.md")).expect("r"),
                "b"
            );
        }
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("(an earlier copy stays)")),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_whose_skill_md_is_a_link_is_skipped_with_a_note() {
        let r = root("r4skillmd");
        skill(&r, &[("a.md", "a")]);
        fs::create_dir_all(r.join(".mdkg/skills/t")).expect("d");
        fs::write(r.join("t-skill.md"), "t").expect("w");
        std::os::unix::fs::symlink("../../../t-skill.md", r.join(".mdkg/skills/t/SKILL.md"))
            .expect("ln");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(!r.join(".agents/skills/t").exists());
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.starts_with(".mdkg/skills/t/SKILL.md is reached through a link")),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_file_linked_to_a_secret_is_refused() {
        let r = root("r3mlink");
        fs::write(r.join(".env"), "API_KEY=sk-test-r3\n").expect("w");
        skill(&r, &[("x.md", "new")]);
        fs::create_dir_all(r.join(".agents/skills/s")).expect("d");
        std::os::unix::fs::symlink("../../../.env", r.join(".agents/skills/s/x.md")).expect("ln");
        install(&r, &DEFAULT_SERVER, false, None).expect_err("linked mirror file");
        assert_eq!(
            fs::read_to_string(r.join(".env")).expect("r"),
            "API_KEY=sk-test-r3\n"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn agents_md_linked_into_a_skill_mirror_is_refused() {
        // Review of 08ff0f9: AGENTS.md linked to a stale mirror file got
        // the file removed, then rewritten with AGENTS.md's text.
        let r = root("r3stale");
        let dir = r.join("undo");
        skill(&r, &[("old.md", "old")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("first");
        fs::remove_file(r.join(".mdkg/skills/s/old.md")).expect("rm");
        fs::remove_file(r.join("AGENTS.md")).expect("rm");
        std::os::unix::fs::symlink(".agents/skills/s/old.md", r.join("AGENTS.md")).expect("ln");
        let e = install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect_err("into a mirror");
        assert!(
            e.message.contains("leads into a skill mirror"),
            "{}",
            e.message
        );
        assert_eq!(
            fs::read_to_string(r.join(".agents/skills/s/old.md")).expect("r"),
            "old"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn files_that_only_look_like_secrets_can_take_install_s_text() {
        for target in [
            "docs/AGENTS.md",
            "CLAUDE.md",
            "docs/id_rsa_rotation.md",
            ".envrc-notes/AGENTS.md",
            "config.env/AGENTS.md",
            "env/AGENTS.md",
            ".env.d/AGENTS.md",
            "keys/server.key.md",
        ] {
            let r = root("r3fp");
            let t = r.join(target);
            fs::create_dir_all(t.parent().expect("p")).expect("d");
            fs::write(&t, "# mine\n").expect("w");
            std::os::unix::fs::symlink(target, r.join("AGENTS.md")).expect("ln");
            install(&r, &DEFAULT_SERVER, true, None)
                .unwrap_or_else(|e| panic!("{target}: {}", e.message));
            let _ = fs::remove_dir_all(r);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_plain_config_file_is_that_file() {
        // Codex's pass on 08ff0f9: `linked` made two keys for one file, so
        // AGENTS.md's text overwrote opencode.json.
        let r = root("r3oneconfig");
        fs::write(r.join("opencode.json"), "{}\n").expect("w");
        std::os::unix::fs::symlink("opencode.json", r.join("AGENTS.md")).expect("ln");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("one file");
        assert!(
            e.message
                .contains("AGENTS.md leads to the same file as opencode.json"),
            "{}",
            e.message
        );
        assert_eq!(
            fs::read_to_string(r.join("opencode.json")).expect("r"),
            "{}\n"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_at_a_config_path_is_refused_without_hanging() {
        // Review of 08ff0f9: even a dry run waited on it forever.
        let r = root("r3fifo");
        fs::create_dir_all(r.join(".codex")).expect("d");
        let fifo = r.join(".codex/config.toml");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let rr = r.clone();
        std::thread::spawn(move || {
            let _ = tx.send(install(&rr, &DEFAULT_SERVER, true, None).map(|_| ()));
        });
        let res = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("install hung on a FIFO");
        let e = res.expect_err("a FIFO");
        assert!(e.message.contains("regular file"), "{}", e.message);
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_file_swapped_for_a_link_into_the_project_is_never_read() {
        // Review of c99eb3b: notes.md, listed as a plain file, becomes a
        // link to the project's .env before install reads it.
        let r = root("r2src");
        fs::write(r.join(".env"), "API_KEY=sk-test-r2\n").expect("w");
        skill(&r, &[("notes.md", "decoy")]);
        let n = r.join(".mdkg/skills/s/notes.md");
        on_source(move || {
            fs::remove_file(&n).expect("rm");
            std::os::unix::fs::symlink("../../../.env", &n).expect("ln");
        });
        install(&r, &DEFAULT_SERVER, false, None).expect_err("linked source file");
        for m in [".agents/skills/s/notes.md", ".claude/skills/s/notes.md"] {
            assert!(!r.join(m).exists(), "{m}");
        }
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_folder_swapped_for_a_link_into_the_project_is_never_read() {
        let r = root("r2srcdir");
        fs::write(r.join(".env"), "API_KEY=sk-test-r2\n").expect("w");
        skill(&r, &[("sub/notes.md", "decoy")]);
        let (sub, moved) = (r.join(".mdkg/skills/s/sub"), r.join("sub-moved"));
        on_source(move || {
            fs::rename(&sub, &moved).expect("mv");
            std::os::unix::fs::symlink("../../..", &sub).expect("ln");
        });
        install(&r, &DEFAULT_SERVER, false, None).expect_err("linked source folder");
        for m in [".agents/skills/s/sub", ".claude/skills/s/sub"] {
            assert!(!r.join(m).exists(), "{m}");
        }
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_retargeted_at_a_secret_while_install_plans_gets_no_write() {
        // AGENTS.md -> CLAUDE.md, and CLAUDE.md becomes a link to .env
        // once install has located its first file.
        let r = root("r2al");
        fs::write(r.join(".env"), "API_KEY=sk-test-r2\n").expect("w");
        fs::write(r.join("CLAUDE.md"), "# Mine\n").expect("w");
        std::os::unix::fs::symlink("CLAUDE.md", r.join("AGENTS.md")).expect("ln");
        let c = r.join("CLAUDE.md");
        on_after_locate(move || {
            fs::remove_file(&c).expect("rm");
            std::os::unix::fs::symlink(".env", &c).expect("ln");
        });
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("secret");
        assert!(e.message.contains("a secret file"), "{}", e.message);
        assert_eq!(
            fs::read_to_string(r.join(".env")).expect("r"),
            "API_KEY=sk-test-r2\n"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_config_folder_retargeted_while_install_plans_leaves_the_other_file_alone() {
        let r = root("r2alc");
        fs::create_dir_all(r.join(".codex")).expect("d");
        fs::write(r.join(".codex/config.toml"), "model = \"x\"\n").expect("w");
        fs::create_dir_all(r.join("docs")).expect("d");
        fs::write(r.join("docs/config.toml"), "the user's own").expect("w");
        let (at, moved) = (r.join(".codex"), r.join("codex-moved"));
        on_after_locate(move || {
            fs::rename(&at, &moved).expect("mv");
            std::os::unix::fs::symlink("docs", &at).expect("ln");
        });
        let _ = install(&r, &DEFAULT_SERVER, false, None);
        assert_eq!(
            fs::read_to_string(r.join("docs/config.toml")).expect("r"),
            "the user's own"
        );
        no_leftovers(&r);
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_config_file_linked_to_a_secret_is_refused() {
        // Review of c99eb3b: install appended its block to the env file.
        for (link, target, text) in [
            ("AGENTS.md", "probe.env", "API_KEY=sk-test-r2\n"),
            (
                "AGENTS.md",
                "deploy.pem",
                concat!("-----BEGIN PRIV", "ATE KEY-----\n"),
            ),
            (".mcp.json", "credentials.json", "{}\n"),
        ] {
            let r = root("r2secret");
            fs::write(r.join(target), text).expect("w");
            std::os::unix::fs::symlink(target, r.join(link)).expect("ln");
            for dry in [true, false] {
                let e = install(&r, &DEFAULT_SERVER, dry, None).expect_err("secret");
                assert!(
                    e.message
                        .contains(&format!("leads to {target}, a secret file")),
                    "{}",
                    e.message
                );
            }
            assert_eq!(fs::read_to_string(r.join(target)).expect("r"), text);
            assert!(!r.join("opencode.json").exists());
            let _ = fs::remove_dir_all(r);
        }
    }

    #[cfg(unix)]
    #[test]
    fn two_config_files_linked_to_one_file_are_refused() {
        let r = root("r2shared");
        fs::write(r.join("shared.txt"), "").expect("w");
        std::os::unix::fs::symlink("shared.txt", r.join("AGENTS.md")).expect("ln");
        fs::create_dir_all(r.join(".codex")).expect("d");
        std::os::unix::fs::symlink("../shared.txt", r.join(".codex/config.toml")).expect("ln");
        let e = install(&r, &DEFAULT_SERVER, false, None).expect_err("one file");
        assert!(
            e.message
                .contains("AGENTS.md leads to the same file as .codex/config.toml"),
            "{}",
            e.message
        );
        assert_eq!(fs::read_to_string(r.join("shared.txt")).expect("r"), "");
        assert!(!r.join(".mcp.json").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn agents_md_linked_to_claude_md_installs_twice_and_undoes() {
        let r = root("r2lay1");
        let dir = r.join("undo");
        fs::write(r.join("CLAUDE.md"), "# Mine\n").expect("w");
        std::os::unix::fs::symlink("CLAUDE.md", r.join("AGENTS.md")).expect("ln");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        let b = install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
        assert!(b.changes.iter().all(|c| c.action == Action::Unchanged));
        let link = |r: &Path| {
            fs::symlink_metadata(r.join("AGENTS.md"))
                .expect("m")
                .file_type()
                .is_symlink()
        };
        assert!(link(&r));
        undo(&r, &dir, false).expect("undo");
        assert_eq!(
            fs::read_to_string(r.join("CLAUDE.md")).expect("r"),
            "# Mine\n"
        );
        assert!(link(&r));
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_root_linked_either_way_installs_settles_and_undoes() {
        for (real, link, target) in [
            (".agents/skills", ".claude/skills", "../.agents/skills"),
            (".claude/skills", ".agents/skills", "../.claude/skills"),
        ] {
            let r = root("r2lay2");
            let dir = r.join("undo");
            fs::create_dir_all(r.join(real)).expect("d");
            fs::create_dir_all(r.join(link).parent().expect("p")).expect("d");
            std::os::unix::fs::symlink(target, r.join(link)).expect("ln");
            skill(&r, &[("scripts/run.sh", "#!/bin/sh\n")]);
            install(&r, &DEFAULT_SERVER, false, Some(&dir))
                .unwrap_or_else(|e| panic!("{real}: {}", e.message));
            let b = install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
            assert!(
                b.changes.iter().all(|c| c.action == Action::Unchanged),
                "{:?}",
                actions(&b)
            );
            // A stale file and a new one.
            fs::remove_file(r.join(".mdkg/skills/s/scripts/run.sh")).expect("rm");
            fs::write(r.join(".mdkg/skills/s/other.md"), "o").expect("w");
            install(&r, &DEFAULT_SERVER, false, Some(&dir))
                .unwrap_or_else(|e| panic!("{real} stale: {}", e.message));
            assert!(!r.join(".agents/skills/s/scripts/run.sh").exists());
            assert!(r.join(".claude/skills/s/other.md").is_file());
            undo(&r, &dir, false).unwrap_or_else(|e| panic!("{real} undo: {}", e.message));
            assert!(
                fs::symlink_metadata(r.join(link))
                    .expect("m")
                    .file_type()
                    .is_symlink()
            );
            assert!(!r.join(real).join("s").exists(), "{real}");
            no_leftovers(&r);
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn a_dry_run_on_a_fresh_project_writes_nothing() {
        let r = root("r2dry");
        install(&r, &DEFAULT_SERVER, true, None).expect("dry");
        assert_eq!(fs::read_dir(&r).expect("r").count(), 0);
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_swapped_for_a_link_inside_the_project_after_the_checks_gets_no_write() {
        // Probe B: a plain AGENTS.md becomes a link to another project file.
        let r = root("swap-b");
        fs::write(r.join("deploy.pem"), "-----BEGIN KEY-----\n").expect("w");
        fs::write(r.join("AGENTS.md"), "# Mine\n").expect("w");
        let at = r.join("AGENTS.md");
        on_apply(move || {
            fs::remove_file(&at).expect("rm");
            std::os::unix::fs::symlink("deploy.pem", &at).expect("ln");
        });
        install(&r, &DEFAULT_SERVER, false, None).expect_err("swapped");
        assert_eq!(
            fs::read_to_string(r.join("deploy.pem")).expect("r"),
            "-----BEGIN KEY-----\n"
        );
        assert!(!r.join(".mcp.json").exists(), "nothing was written");
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn undo_never_removes_through_a_folder_linked_inside_the_project_after_its_checks() {
        // Probe C: during undo, `.codex` becomes a link to docs/, which has
        // a config.toml of its own.
        let r = root("swap-c");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        fs::create_dir_all(r.join("docs")).expect("mkdir");
        fs::write(r.join("docs/config.toml"), "the user's own").expect("w");
        let (at, moved) = (r.join(".codex"), r.join("codex-moved"));
        on_apply(move || {
            fs::rename(&at, &moved).expect("mv");
            std::os::unix::fs::symlink("docs", &at).expect("ln");
        });
        undo(&r, &dir, false).expect_err("swapped");
        assert_eq!(
            fs::read_to_string(r.join("docs/config.toml")).expect("r"),
            "the user's own"
        );
        assert!(r.join(".mcp.json").exists(), "nothing was undone");
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn skills_under_a_linked_mdkg_folder_arent_mirrored() {
        // Probe D: `.mdkg` itself links outside the project.
        let r = root("linkedmdkg");
        let outside = root("linkedmdkg-outside");
        fs::create_dir_all(outside.join(".mdkg/skills/ext")).expect("d");
        fs::write(outside.join(".mdkg/skills/ext/SKILL.md"), "from outside").expect("w");
        std::os::unix::fs::symlink(outside.join(".mdkg"), r.join(".mdkg")).expect("ln");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(!r.join(".agents/skills/ext").exists());
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains(".mdkg/skills/ext is reached through a link")),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_folder_linked_inside_the_project_is_refused_and_nothing_there_is_deleted() {
        // Codex's pass of the audit (2026-10-22): the stale-file pass listed
        // docs/ through the link and deleted docs/notes.txt.
        let r = root("innerlink");
        skill(&r, &[("a.md", "a")]);
        fs::create_dir_all(r.join("docs")).expect("mkdir");
        fs::write(r.join("docs/notes.txt"), "keep me").expect("w");
        fs::create_dir_all(r.join(".agents/skills")).expect("mkdir");
        std::os::unix::fs::symlink("../../docs", r.join(".agents/skills/s")).expect("ln");
        for dry in [true, false] {
            let e = install(&r, &DEFAULT_SERVER, dry, None).expect_err("linked skill folder");
            assert_eq!(e.code, CODE_CONFLICT);
            assert!(
                e.message.contains(".agents/skills/s is a link"),
                "{}",
                e.message
            );
        }
        assert_eq!(
            fs::read_to_string(r.join("docs/notes.txt")).expect("r"),
            "keep me"
        );
        assert!(!r.join("docs/a.md").exists() && !r.join(".mcp.json").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_source_skill_isnt_mirrored_and_a_note_says_so() {
        let r = root("linkedsource");
        let elsewhere = root("linkedsource-elsewhere");
        fs::write(elsewhere.join("SKILL.md"), "not the project's").expect("w");
        skill(&r, &[("a.md", "a")]);
        std::os::unix::fs::symlink(&elsewhere, r.join(".mdkg/skills/ext")).expect("ln");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(r.join(".agents/skills/s/a.md").is_file());
        assert!(!r.join(".agents/skills/ext").exists() && !r.join(".claude/skills/ext").exists());
        assert!(
            report
                .notes
                .iter()
                .any(|n| n
                    .contains(".mdkg/skills/ext is reached through a link, so it isn't mirrored")),
            "{:?}",
            report.notes
        );
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(elsewhere);
    }

    #[cfg(unix)]
    #[test]
    fn hard_linked_files_in_two_folders_dont_make_the_folders_one() {
        let r = root("twofolders");
        skill(&r, &[("Y/a.md", "a"), ("X/b.md", "b")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let m = r.join(".agents/skills/s");
        fs::hard_link(m.join("Y/a.md"), m.join("X/a.md")).expect("link");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(m.join("X/b.md").exists(), "{:?}", actions(&report));
        assert!(!m.join("X/a.md").exists());
        let again = install(&r, &DEFAULT_SERVER, false, None).expect("again");
        assert!(
            again.changes.iter().all(|c| c.action == Action::Unchanged),
            "{:?}",
            actions(&again)
        );
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_get_the_usual_mode() {
        let r = root("newmode");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        for f in [
            "AGENTS.md",
            ".mcp.json",
            "opencode.json",
            ".codex/config.toml",
        ] {
            assert_eq!(mode(&r.join(f)), Some(0o644), "{f}");
        }
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_comment_after_an_inline_mcp_servers_is_kept() {
        let r = root("inlinecodex");
        fs::create_dir_all(r.join(".codex")).expect("mkdir");
        fs::write(
            r.join(".codex/config.toml"),
            "mcp_servers = { other = { command = \"x\" } }\n# tail\n",
        )
        .expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let after = fs::read_to_string(r.join(".codex/config.toml")).expect("r");
        assert!(after.contains("# tail"), "{after}");
        assert!(after.contains("mdkg"), "{after}");
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_whose_files_are_only_hard_linked_isnt_rewritten() {
        let r = root("onlylinked");
        skill(&r, &[("Y/a.md", "a"), ("Y/c.md", "c"), ("X/b.md", "b")]);
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let m = r.join(".agents/skills/s");
        fs::hard_link(m.join("Y/a.md"), m.join("X/a.md")).expect("link");
        let report = install(&r, &DEFAULT_SERVER, false, None).expect("install");
        assert!(
            !actions(&report)
                .iter()
                .any(|(p, a)| p.ends_with("Y/c.md") && *a != Action::Unchanged),
            "{:?}",
            actions(&report)
        );
        let _ = fs::remove_dir_all(r);
    }

    /// Every file under `r`, with its bytes and mode, outside `.mdkg` (the
    /// source).
    fn snapshot(r: &Path) -> Vec<(String, Vec<u8>, u32)> {
        use std::os::unix::fs::PermissionsExt;
        let mut out = Vec::new();
        let mut stack = vec![r.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).expect("dir").flatten() {
                let p = e.path();
                // The undo record and its lock, which tests keep in the
                // project (install keeps them in the git folder).
                if p.starts_with(r.join(".mdkg"))
                    || p.starts_with(r.join("undo"))
                    || p == r.join("undo.lock")
                {
                    continue;
                }
                let perm = fs::metadata(&p).expect("stat").permissions().mode() & 0o7777;
                if p.is_dir() {
                    out.push((rel(r, &p) + "/", Vec::new(), perm));
                    stack.push(p);
                } else {
                    out.push((rel(r, &p), fs::read(&p).expect("read"), perm));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn undo_takes_a_fresh_project_back_to_nothing() {
        let r = root("undofresh");
        skill(&r, &[("a.md", "a"), ("sub/b.md", "b")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        assert!(r.join(".mcp.json").exists() && r.join(".claude/skills/s/a.md").exists());
        // A dry run changes nothing.
        let dry = undo(&r, &dir, true).expect("dry");
        assert!(!dry.changes.is_empty());
        assert!(r.join(".mcp.json").exists());
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        assert!(!dir.exists(), "the record goes with the undo");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_sync_from_a_graph_cache_never_writes_it() {
        let (source, r) = (root("cache"), root("checkout"));
        skill(&source, &[]);
        fs::write(
            source.join(".mdkg/config.json"),
            "{\"projections\": [\"hooks:claude\"]}\n",
        )
        .expect("w");
        let before = snapshot(&source);
        // A canonical hook file the cache lacks isn't written there.
        let hooks = Projections::of(&["hooks:claude"]);
        let e = install_listed(
            &source,
            &r,
            &DEFAULT_SERVER,
            &hooks,
            &[],
            &|_| true,
            false,
            None,
        )
        .expect_err("refused");
        assert_eq!(e.code, CODE_CONFLICT, "{e:?}");
        assert!(e.message.contains("never writes the graph cache"), "{e:?}");
        // Nor is the config's list changed there.
        let e = install_changing_from(
            &source,
            &r,
            &DEFAULT_SERVER,
            &["mcp:claude"],
            &[],
            None,
            false,
            None,
        )
        .expect_err("refused");
        assert_eq!(e.code, projection::CODE_CONFIG, "{e:?}");
        assert!(e.message.contains("not in the graph cache"), "{e:?}");
        assert_eq!(snapshot(&source), before);
        assert!(!r.join(".claude").exists());
        let _ = (fs::remove_dir_all(source), fs::remove_dir_all(r));
    }

    #[test]
    fn ignored_hook_files_go_in_gitignore_and_undo_puts_it_back() {
        // (found, what undo leaves): a file with no final newline keeps the
        // one install added before its lines.
        for (found, after) in [
            (None, None),
            (
                Some("target\n/.codex/hooks.json"),
                Some("target\n/.codex/hooks.json\n"),
            ),
            (Some("x"), Some("x\n")),
        ] {
            let r = root("ignorefiles");
            if let Some(text) = found {
                fs::write(r.join(".gitignore"), text).expect("w");
            }
            let dir = r.join("undo");
            let targets = [".claude/settings.json", ".codex/hooks.json"];
            let added = ignore_files(&r, &targets, Some(&dir)).expect("ignore");
            let text = fs::read_to_string(r.join(".gitignore")).expect("read");
            assert!(text.contains("/.claude/settings.json\n"), "{text}");
            assert_eq!(text.matches(".codex/hooks.json").count(), 1, "{text}");
            assert!(
                text.lines().all(|l| l != "x/.claude/settings.json"),
                "{text}"
            );
            assert_eq!(
                added.len(),
                if found == Some("target\n/.codex/hooks.json") {
                    1
                } else {
                    2
                }
            );
            // Held lines aren't written again.
            assert!(
                ignore_files(&r, &targets, Some(&dir))
                    .expect("again")
                    .is_empty()
            );
            undo(&r, &dir, false).expect("undo");
            assert_eq!(
                fs::read_to_string(r.join(".gitignore")).ok().as_deref(),
                after,
                "{found:?}"
            );
            assert!(!dir.exists(), "the record goes with the undo");
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn undo_takes_out_its_gitignore_lines_after_the_user_edits_the_file() {
        // dec-01a18ee0 item 12: install owns its lines, not the file.
        for created in [true, false] {
            let r = root("ignoreedit");
            if !created {
                fs::write(r.join(".gitignore"), "/build\n").expect("w");
            }
            let dir = r.join("undo");
            ignore_files(&r, &[".claude/settings.json"], Some(&dir)).expect("ignore");
            let mut text = fs::read_to_string(r.join(".gitignore")).expect("read");
            text.push_str("target/\n");
            fs::write(r.join(".gitignore"), &text).expect("edit");
            undo(&r, &dir, false).expect("undo never refuses for a .gitignore edit");
            let want = if created {
                "target/\n"
            } else {
                "/build\ntarget/\n"
            };
            assert_eq!(
                fs::read_to_string(r.join(".gitignore")).expect("kept"),
                want
            );
            // The user's file stays even when install made it; one left
            // empty goes.
            let r2 = root("ignoreempty");
            let dir2 = r2.join("undo");
            ignore_files(&r2, &[".codex/hooks.json"], Some(&dir2)).expect("ignore");
            undo(&r2, &dir2, false).expect("undo");
            assert!(!r2.join(".gitignore").exists());
            let _ = (fs::remove_dir_all(r), fs::remove_dir_all(r2));
        }
    }

    #[test]
    fn install_owns_its_exclude_lines_and_undo_takes_out_only_them() {
        // #13251: lines a failed write was excluded for go back out; undo
        // takes out install's, not the user's or another checkout's.
        let r = root("excludeown");
        let common = root("excludecommon");
        let file = common.join("info/exclude");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, "# git's\n/.mdkg-edit/").expect("w");
        let install = common.join("mdkg/install");
        let dir = install.join("a");
        let lines = |l: &[&str]| l.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let added = exclude_lines(
            &r,
            &file,
            &lines(&["/.mdkg-edit/", "/.mcp.json", "/x"]),
            Some(&dir),
        )
        .expect("exclude");
        assert_eq!(added, lines(&["/.mcp.json", "/x"]));
        assert_eq!(
            fs::read_to_string(&file).expect("r"),
            "# git's\n/.mdkg-edit/\n/.mcp.json\n/x\n"
        );
        unexclude_lines(&r, &file, &lines(&["/x"]), Some(&dir)).expect("back");
        assert_eq!(
            fs::read_to_string(&file).expect("r"),
            "# git's\n/.mdkg-edit/\n/.mcp.json\n"
        );
        // Another checkout of the clone holds the same line.
        let r2 = root("excludeother");
        exclude_lines(
            &r2,
            &file,
            &lines(&["/.mcp.json", "/y"]),
            Some(&install.join("b")),
        )
        .expect("other");
        fs::write(r.join("keep.txt"), "user\n").expect("w");
        undo(&r, &dir, false).expect("undo with only the exclude record");
        assert_eq!(
            fs::read_to_string(&file).expect("r"),
            "# git's\n/.mdkg-edit/\n/.mcp.json\n/y\n",
            "the line the other checkout relies on stays"
        );
        assert!(!dir.exists());
        // It's the other's now: the last undo takes it out.
        let report = undo(&r2, &install.join("b"), false).expect("undo the other");
        assert!(
            report.notes.iter().any(|n| n.contains("info/exclude")),
            "{report:?}"
        );
        assert_eq!(
            fs::read_to_string(&file).expect("r"),
            "# git's\n/.mdkg-edit/\n"
        );
        let _ = (
            fs::remove_dir_all(r),
            fs::remove_dir_all(r2),
            fs::remove_dir_all(common),
        );
    }

    #[test]
    fn a_record_of_an_earlier_checkout_at_this_path_is_set_aside() {
        // Orchestrator #13845: records carry the checkout's git folder
        // identity; one made by an earlier checkout at this path is never
        // applied: undo refuses it, install sets it aside and starts anew.
        let r = root("stalecheckout");
        fs::create_dir_all(r.join(".git")).expect("git dir");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        let dir = root("stalecheckout-undo").join("u");
        install_changing(&r, &DEFAULT_SERVER, &["mcp:claude"], &[], false, Some(&dir))
            .expect("install");
        let manifest = fs::read_to_string(dir.join("manifest.json")).expect("manifest");
        let id = checkout_stamp(&r);
        assert!(!id.is_empty() && manifest.contains(&id), "{manifest}");
        assert!(
            r.join(".git").join(CHECKOUT_ID).is_file(),
            "kept in the git folder"
        );
        assert_eq!(set_aside_stale(&r, &dir).expect("same checkout"), None);
        // A new checkout at the same path: a new git folder, which has
        // no id yet, so inode reuse can't matter (#13961): removed first,
        // then made, as a filesystem may hand the inode out again.
        fs::remove_dir_all(r.join(".git")).expect("rm");
        fs::create_dir_all(r.join(".git")).expect("new git dir");
        let e = undo(&r, &dir, false).expect_err("stale");
        assert!(e.message.contains("earlier checkout"), "{e:?}");
        assert!(r.join(".mcp.json").exists(), "nothing undone");
        let note = set_aside_stale(&r, &dir).expect("aside").expect("note");
        assert!(note.contains("set aside"), "{note}");
        assert!(!dir.exists());
        let aside: Vec<_> = fs::read_dir(dir.parent().expect("parent"))
            .expect("ls")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("u.stale-"))
            .collect();
        assert_eq!(aside.len(), 1);
        assert!(aside[0].path().join("manifest.json").is_file(), "kept");
        install_changing(&r, &DEFAULT_SERVER, &[], &[], false, Some(&dir)).expect("fresh");
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(dir.parent().expect("parent"));
    }

    #[test]
    fn a_set_aside_record_s_exclude_lines_become_the_new_checkout_s() {
        // #13961 major 3: the earlier checkout added the line; the new one
        // at the same path finds it there, and its undo still takes it out.
        let r = root("staleowner");
        fs::create_dir_all(r.join(".git")).expect("git dir");
        let common = root("staleowner-common");
        let file = common.join("info/exclude");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, "").expect("w");
        let dir = common.join("mdkg/install/a");
        let line = vec!["/.codex/config.toml".to_string()];
        exclude_lines(&r, &file, &line, Some(&dir)).expect("added");
        fs::remove_dir_all(r.join(".git")).expect("rm");
        fs::create_dir_all(r.join(".git")).expect("new git dir");
        assert!(set_aside_stale(&r, &dir).expect("aside").is_some());
        assert!(
            exclude_lines(&r, &file, &line, Some(&dir))
                .expect("found")
                .is_empty()
        );
        undo(&r, &dir, false).expect("undo");
        assert_eq!(fs::read_to_string(&file).expect("r"), "", "taken out");
        let _ = (fs::remove_dir_all(r), fs::remove_dir_all(common));
    }

    #[test]
    fn a_set_aside_interrupted_before_its_successor_moved_in_finishes() {
        // #14194: the successor record, made beside the folder, is moved in
        // by the next install when an interruption left it there.
        let r = root("nextrec");
        fs::create_dir_all(r.join(".git")).expect("git dir");
        let common = root("nextrec-common");
        let file = common.join("info/exclude");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, "").expect("w");
        let dir = common.join("mdkg/install/a");
        let line = vec!["/.codex/config.toml".to_string()];
        exclude_lines(&r, &file, &line, Some(&dir)).expect("added");
        // As the set-aside leaves things between its two renames.
        let next = dir.with_file_name(format!("a{NEXT}"));
        fs::rename(&dir, &next).expect("as if");
        assert_eq!(set_aside_stale(&r, &dir).expect("finish"), None);
        assert!(dir.join(EXCLUDE_RECORD).is_file(), "moved in");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(fs::read_to_string(&file).expect("r"), "", "still owned");
        let _ = (fs::remove_dir_all(r), fs::remove_dir_all(common));
    }

    #[test]
    fn only_a_set_aside_folder_s_own_name_marks_it_stale() {
        // #13961: a clone whose path holds `.stale-` still counts the other
        // checkouts' records.
        let r = root("stalepath");
        let r2 = root("stalepath-other");
        let common = root("in.stale-branch");
        let file = common.join("info/exclude");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, "").expect("w");
        let install = common.join("mdkg/install");
        let line = vec!["/.mcp.json".to_string()];
        exclude_lines(&r, &file, &line, Some(&install.join("a"))).expect("a");
        exclude_lines(&r2, &file, &line, Some(&install.join("b"))).expect("b relies");
        undo(&r, &install.join("a"), false).expect("undo a");
        assert_eq!(
            fs::read_to_string(&file).expect("r"),
            "/.mcp.json\n",
            "b relies on it"
        );
        let _ = (
            fs::remove_dir_all(r),
            fs::remove_dir_all(r2),
            fs::remove_dir_all(common),
        );
    }

    #[test]
    fn an_unstamped_manifest_from_0_7_0_is_still_accepted() {
        let r = root("unstamped");
        fs::create_dir_all(r.join(".git")).expect("git dir");
        skill(&r, &[]);
        fs::write(r.join(".mdkg/config.json"), "{\"projections\": []}\n").expect("w");
        let dir = root("unstamped-undo").join("u");
        install_changing(&r, &DEFAULT_SERVER, &["mcp:claude"], &[], false, Some(&dir))
            .expect("install");
        let path = dir.join("manifest.json");
        let mut m: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("r")).expect("json");
        m.as_object_mut().expect("object").remove("checkout");
        fs::write(&path, m.to_string()).expect("w");
        assert_eq!(set_aside_stale(&r, &dir).expect("accepted"), None);
        undo(&r, &dir, false).expect("undo");
        assert!(!r.join(".mcp.json").exists());
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_dir_all(dir.parent().expect("parent"));
    }

    #[test]
    fn exclude_records_are_used_only_as_far_as_they_can_be_trusted() {
        // #13895: undo writes only the clone's own info/exclude; a failed
        // write leaves no record of owning its lines; another checkout's
        // record that can't be read keeps every line.
        let r = root("excludetrust");
        let common = root("excludetrust-common");
        let file = common.join("info/exclude");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, "").expect("w");
        let install = common.join("mdkg/install");
        let dir = install.join("a");
        let lines = vec!["/.mcp.json".to_string()];
        // A record naming another file is refused, and nothing is written.
        let elsewhere = r.join("victim.txt");
        fs::write(&elsewhere, "keep\n").expect("w");
        exclude_lines(&r, &elsewhere, &lines, Some(&dir)).ok();
        let e = undo(&r, &dir, false).expect_err("forged");
        assert!(e.message.contains("other than this clone"), "{e:?}");
        assert_eq!(
            fs::read_to_string(&elsewhere).expect("r"),
            "keep\n/.mcp.json\n"
        );
        let _ = fs::remove_dir_all(&install);
        // A failed write: the record doesn't own the line.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let info = file.parent().expect("info");
            fs::set_permissions(info, fs::Permissions::from_mode(0o555)).expect("chmod");
            let failed = exclude_lines(&r, &file, &lines, Some(&dir));
            fs::set_permissions(info, fs::Permissions::from_mode(0o755)).expect("chmod");
            assert!(failed.is_err());
            let lines = exclude_record_lines(&r, &dir).expect("read");
            assert!(lines.is_empty(), "{lines:?}");
        }
        // An unreadable record beside it: undo keeps the line.
        exclude_lines(&r, &file, &lines, Some(&dir)).expect("exclude");
        fs::create_dir_all(install.join("b")).expect("dir");
        fs::write(install.join("b").join(EXCLUDE_RECORD), "not json").expect("w");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(fs::read_to_string(&file).expect("r"), "/.mcp.json\n");
        let _ = (fs::remove_dir_all(r), fs::remove_dir_all(common));
    }

    #[test]
    fn a_gitignore_record_of_another_project_is_refused() {
        // Checked as the manifest's root is: a checkout recreated at the
        // undo folder's path never takes another project's lines out.
        let r = root("ignoreroot");
        let dir = r.join("undo");
        ignore_files(&r, &[".codex/hooks.json"], Some(&dir)).expect("ignore");
        let path = dir.join(IGNORE_RECORD);
        let mut record: Value =
            serde_json::from_slice(&fs::read(&path).expect("read")).expect("parse");
        let canonical = fs::canonicalize(&r).expect("root").display().to_string();
        assert_eq!(record["root"].as_str(), Some(canonical.as_str()));
        record["root"] = "/elsewhere".into();
        fs::write(&path, serde_json::to_vec(&record).expect("json")).expect("w");
        let before = fs::read(r.join(".gitignore")).expect("before");
        let e = undo(&r, &dir, false).expect_err("another project's record");
        assert!(e.message.contains("record of another project"), "{e:?}");
        assert_eq!(fs::read(r.join(".gitignore")).expect("after"), before);
        assert!(
            ignore_files(&r, &[".claude/settings.json"], Some(&dir)).is_err(),
            "install refuses it too"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_puts_each_agent_config_back_byte_for_byte_after_two_installs() {
        let r = root("undokeep");
        fs::create_dir_all(r.join(".codex")).expect("mkdir");
        fs::write(
            r.join(".mcp.json"),
            r#"{"mcpServers": {"other": {"command": "x"}}, "keep": 1}"#,
        )
        .expect("w");
        fs::write(
            r.join(".codex/config.toml"),
            "# mine\nmodel = \"x\"\n\n[mcp_servers.other]\ncommand = \"y\" # note\n",
        )
        .expect("w");
        fs::write(r.join("opencode.json"), r#"{"theme": "dark", "mcp": {}}"#).expect("w");
        fs::write(r.join("AGENTS.md"), "# Our rules\n\nBe kind.\n").expect("w");
        skill(&r, &[("a.md", "a")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        // A second install that changes a mirror keeps the first record.
        skill(&r, &[("a.md", "a2")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
        assert_ne!(snapshot(&r), before);
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_when_a_file_changed_since_install_and_changes_nothing() {
        let r = root("undoedit");
        fs::write(r.join("opencode.json"), r#"{"theme": "dark"}"#).expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        // The user edits two of install's files afterwards.
        let installed = fs::read_to_string(r.join("opencode.json")).expect("r");
        let edited = installed.replace("dark", "light");
        assert_ne!(
            edited, installed,
            "the undo fixture must change the installed config"
        );
        fs::write(r.join("opencode.json"), &edited).expect("w");
        fs::write(r.join(".mcp.json"), r#"{"mcpServers": {}}"#).expect("w");
        let after_edit = snapshot(&r);
        for dry in [true, false] {
            let e = undo(&r, &dir, dry).expect_err("edited");
            assert_eq!(e.code, CODE_UNDO_CHANGED);
            assert!(e.message.contains(".mcp.json") && e.message.contains("opencode.json"));
            assert!(!e.message.contains("AGENTS.md"), "{}", e.message);
        }
        assert_eq!(snapshot(&r), after_edit, "nothing was undone");
        assert!(dir.join("manifest.json").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_without_a_record_says_so() {
        let r = root("undonone");
        let e = undo(&r, &r.join("undo"), false).expect_err("none");
        assert!(e.message.contains("no install to undo"), "{}", e.message);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_puts_back_a_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("undomode");
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        fs::set_permissions(r.join("AGENTS.md"), fs::Permissions::from_mode(0o640)).expect("chmod");
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_leaves_a_file_install_made_and_the_user_deleted() {
        let r = root("undogone");
        skill(&r, &[("a.md", "a")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        fs::remove_file(r.join(".mcp.json")).expect("rm");
        let dry = undo(&r, &dir, true).expect("dry");
        assert!(dry.changes.iter().all(|c| c.path != ".mcp.json"));
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_still_works_after_an_install_that_stopped_halfway() {
        let r = root("undocrash");
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        fs::write(r.join("opencode.json"), r#"{"theme": "dark"}"#).expect("w");
        skill(&r, &[("a.md", "a")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        // Install records, then writes only the first two files.
        let plan = planned(&r, &DEFAULT_SERVER).expect("plan");
        record_before(&r, &dir, &plan).expect("record");
        apply_all(&r, &plan[..2]).expect("apply");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_can_be_run_again_after_it_stopped_halfway() {
        let r = root("undoresume");
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        fs::write(r.join("opencode.json"), r#"{"theme": "dark"}"#).expect("w");
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        // As if undo put AGENTS.md back and removed .mcp.json, then stopped.
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        fs::remove_file(r.join(".mcp.json")).expect("rm");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn an_install_that_changes_nothing_records_nothing() {
        let r = root("undoempty");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
        assert!(!dir.join("manifest.json").exists());
        let e = undo(&r, &dir, false).expect_err("none");
        assert!(e.message.contains("no install to undo"), "{}", e.message);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_a_record_that_names_other_files_or_another_project() {
        let r = root("undotamper");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        let path = dir.join("manifest.json");
        let good = fs::read_to_string(&path).expect("r");
        let m: Value = serde_json::from_str(&good).expect("parse");
        let mut bad = Vec::new();
        for name in [
            "../outside",
            "src/main.rs",
            "/etc/hosts",
            ".claude/skills/../../x",
        ] {
            let mut t = m.clone();
            t["records"][0]["path"] = name.into();
            bad.push(t);
        }
        let mut other = m.clone();
        other["root"] = "/somewhere/else".into();
        bad.push(other);
        for t in bad {
            fs::write(&path, serde_json::to_string(&t).expect("json")).expect("w");
            let after = snapshot(&r);
            let e = undo(&r, &dir, false).expect_err("tampered");
            assert_eq!(e.code, CODE_UNDO_CHANGED, "{}", e.message);
            assert_eq!(snapshot(&r), after);
        }
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_an_object_that_doesnt_hold_what_was_recorded() {
        let r = root("undoobject");
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        let id = sha256(b"# Ours\n");
        fs::write(dir.join("objects").join(&id), "tampered").expect("w");
        let after = snapshot(&r);
        let e = undo(&r, &dir, false).expect_err("object");
        assert_eq!(e.code, CODE_UNDO_CHANGED, "{}", e.message);
        assert!(
            e.hint
                .as_deref()
                .is_some_and(|h| h.contains("install --undo")),
            "{:?}",
            e.hint
        );
        assert_eq!(snapshot(&r), after);
        // A later install repairs the object rather than trusting its name.
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
        assert_eq!(
            fs::read(dir.join("objects").join(&id)).expect("r"),
            b"# Ours\n"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn install_checks_the_copies_undo_would_put_back_first() {
        // #13910: a missing or damaged copy refuses the install up front,
        // unless the file holds those bytes again, which install repairs.
        let r = root("checkobjects");
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        check_records(&r, &dir).expect("intact");
        let id = sha256(b"# Ours\n");
        fs::remove_file(dir.join("objects").join(&id)).expect("rm");
        let e = check_records(&r, &dir).expect_err("missing copy");
        assert!(e.message.contains("damaged or missing"), "{e:?}");
        fs::write(r.join("AGENTS.md"), "# Ours\n").expect("w");
        check_records(&r, &dir).expect("repairable");
        // Checking writes nothing (#14282); the repair stores it anew, since
        // a sync that leaves the file as it is never does (#14149).
        assert!(!dir.join("objects").join(&id).exists(), "read-only check");
        repair_records(&r, &dir).expect("repair");
        assert_eq!(
            fs::read(dir.join("objects").join(&id)).expect("stored anew"),
            b"# Ours\n"
        );
        // An intact copy: the file isn't read at all, so a FIFO there can't
        // hang install; a missing copy, with a FIFO there, refuses.
        #[cfg(unix)]
        {
            fs::remove_file(r.join("AGENTS.md")).expect("rm");
            let made = std::process::Command::new("mkfifo")
                .arg(r.join("AGENTS.md"))
                .status()
                .expect("mkfifo");
            assert!(made.success());
            check_records(&r, &dir).expect("intact, not read");
            fs::remove_file(dir.join("objects").join(&id)).expect("rm");
            let e = check_records(&r, &dir).expect_err("a FIFO is no copy");
            assert!(e.message.contains("damaged or missing"), "{e:?}");
        }
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn a_lost_copy_recovers_through_an_in_project_link() {
        // #14282: AGENTS.md -> CLAUDE.md, a layout install and undo
        // support, recovers a lost copy like it installs.
        let r = root("linkrecover");
        fs::write(r.join("CLAUDE.md"), "# Ours\n").expect("w");
        std::os::unix::fs::symlink("CLAUDE.md", r.join("AGENTS.md")).expect("ln");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        let id = sha256(b"# Ours\n");
        let object = dir.join("objects").join(&id);
        assert!(object.is_file(), "a copy");
        fs::remove_file(&object).expect("lost");
        fs::write(r.join("CLAUDE.md"), "# Ours\n").expect("put back");
        check_records(&r, &dir).expect("recoverable through the link");
        repair_records(&r, &dir).expect("repair");
        assert!(object.is_file(), "stored anew");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_leaves_folders_the_user_had_before_install() {
        let r = root("undodirs");
        fs::create_dir_all(r.join(".claude")).expect("mkdir");
        skill(&r, &[("a.md", "a")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        undo(&r, &dir, false).expect("undo");
        assert!(r.join(".claude").is_dir(), "the user's folder stays");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    const SERVER2: Server<'static> = Server {
        command: "mdkg",
        args: &["mcp", "--v2"],
        actor: None,
    };

    /// AGENTS.md with a line of the user's own after install's block.
    fn edit_agents(r: &Path) {
        let mut t = fs::read_to_string(r.join("AGENTS.md")).expect("r");
        t.push_str("\nMy own notes.\n");
        fs::write(r.join("AGENTS.md"), &t).expect("w");
    }

    #[test]
    fn a_later_install_never_takes_a_users_edit_for_its_own() {
        for touch_skill in [false, true] {
            let r = root("undobless");
            fs::write(r.join("AGENTS.md"), "# Rules\n").expect("w");
            skill(&r, &[("a.md", "a")]);
            let dir = r.join("undo");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
            edit_agents(&r);
            if touch_skill {
                skill(&r, &[("a.md", "a2")]);
            }
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
            let kept = fs::read(r.join("AGENTS.md")).expect("r");
            let e = undo(&r, &dir, false).expect_err("edited");
            assert!(e.message.contains("AGENTS.md"), "{}", e.message);
            assert_eq!(fs::read(r.join("AGENTS.md")).expect("r"), kept);
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn a_write_install_didnt_make_stays_unconfirmed() {
        let r = root("undorace");
        fs::write(r.join("AGENTS.md"), "# Rules\n").expect("w");
        let dir = r.join("undo");
        let plan = planned(&r, &DEFAULT_SERVER).expect("plan");
        let m = record_before(&r, &dir, &plan).expect("record");
        apply_all(&r, &plan).expect("apply");
        // Someone writes AGENTS.md between install's write and its check.
        edit_agents(&r);
        record_after(&r, &dir, m, &plan).expect("after");
        let e = undo(&r, &dir, false).expect_err("raced");
        assert!(e.message.contains("AGENTS.md"), "{}", e.message);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_second_install_that_stopped_halfway_can_be_undone_or_run_again() {
        for rerun in [false, true] {
            let r = root("undocrash2");
            fs::write(
                r.join(".mcp.json"),
                r#"{"mcpServers": {"mine": {"command": "x"}}}"#,
            )
            .expect("w");
            fs::write(r.join("opencode.json"), r#"{"theme": "dark"}"#).expect("w");
            let before = snapshot(&r);
            let dir = r.join("undo");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install 1");
            let plan = planned(&r, &SERVER2).expect("plan");
            record_before(&r, &dir, &plan).expect("record");
            apply_all(&r, &plan[..1]).expect("only .mcp.json");
            if rerun {
                install(&r, &SERVER2, false, Some(&dir)).expect("rerun");
            }
            undo(&r, &dir, false).expect("undo");
            assert_eq!(snapshot(&r), before);
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn a_file_and_a_folder_can_trade_places_with_a_record() {
        // An install-made folder becomes a file, and back.
        let r = root("undotrade");
        skill(&r, &[("x/inner.md", "in")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        skill(&r, &[("x", "now a file")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("folder to file");
        assert!(r.join(".claude/skills/s/x").is_file());
        skill(&r, &[("x/inner.md", "in")]);
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        // A user's file where install puts a folder, and back.
        let r = root("undotrade2");
        skill(&r, &[("x/a.md", "a folder now")]);
        fs::create_dir_all(r.join(".claude/skills/s")).expect("mkdir");
        fs::write(r.join(".claude/skills/s/x"), "USER FILE").expect("w");
        let before = snapshot(&r);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        assert!(r.join(".claude/skills/s/x").is_dir());
        undo(&r, &dir, true).expect("dry");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_a_file_back_where_the_user_filled_a_folder() {
        let r = root("undofilled");
        skill(&r, &[("x/a.md", "a folder now")]);
        fs::create_dir_all(r.join(".claude/skills/s")).expect("mkdir");
        fs::write(r.join(".claude/skills/s/x"), "USER FILE").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        for mine in ["mine.md", "sub/mine.md"] {
            let path = r.join(".claude/skills/s/x").join(mine);
            fs::create_dir_all(path.parent().expect("p")).expect("mkdir");
            fs::write(&path, "mine").expect("w");
            let after = snapshot(&r);
            let e = undo(&r, &dir, false).expect_err("filled");
            assert!(e.message.contains(".claude/skills/s/x"), "{}", e.message);
            assert_eq!(snapshot(&r), after);
            fs::remove_file(&path).expect("rm");
        }
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_keeps_a_users_empty_skill_folder() {
        let r = root("undoemptydir");
        skill(&r, &[("a.md", "a")]);
        fs::create_dir_all(r.join(".claude/skills/s")).expect("mkdir");
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_puts_back_a_stale_file_a_new_case_variant_replaced() {
        let r = root("undocasestale");
        skill(&r, &[("a.md", "a")]);
        fs::create_dir_all(r.join(".claude/skills/s")).expect("mkdir");
        fs::write(r.join(".claude/skills/s/notes.md"), "USER").expect("w");
        fs::write(r.join(".claude/skills/s/a.md"), "a").expect("w");
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        skill(&r, &[("a.md", "a"), ("Notes.md", "NEW")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_puts_back_a_mode_only_change() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("undomodeonly");
        skill(&r, &[("run.sh", "echo")]);
        let src = r.join(".mdkg/skills/s/run.sh");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).expect("chmod");
        for m in [".claude/skills/s", ".agents/skills/s"] {
            fs::create_dir_all(r.join(m)).expect("mkdir");
            fs::write(r.join(m).join("SKILL.md"), "x").expect("w");
            fs::write(r.join(m).join("run.sh"), "echo").expect("w");
            fs::set_permissions(r.join(m).join("run.sh"), fs::Permissions::from_mode(0o644))
                .expect("chmod");
        }
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_never_writes_into_a_git_folder() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("undogit");
        fs::create_dir_all(r.join(".git/hooks")).expect("mkdir");
        skill(&r, &[("a.md", "a")]);
        let stale = r.join(".claude/skills/s/pre-commit");
        fs::create_dir_all(stale.parent().expect("p")).expect("mkdir");
        fs::write(&stale, "#!/bin/sh\n").expect("w");
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o755)).expect("chmod");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        assert!(!stale.exists());
        // The mirror folder becomes a link into git's hooks, which hold
        // what the mirror did.
        for f in ["SKILL.md", "a.md"] {
            fs::rename(
                r.join(".claude/skills/s").join(f),
                r.join(".git/hooks").join(f),
            )
            .expect("mv");
        }
        fs::remove_dir(r.join(".claude/skills/s")).expect("rmdir");
        std::os::unix::fs::symlink(r.join(".git/hooks"), r.join(".claude/skills/s")).expect("ln");
        let e = undo(&r, &dir, false).expect_err("git");
        assert!(
            e.message
                .contains("leads into a .git folder, so nothing was undone"),
            "{}",
            e.message
        );
        assert!(!r.join(".git/hooks/pre-commit").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_to_split_a_hard_link_made_since() {
        let r = root("undolink");
        fs::write(r.join("AGENTS.md"), "# Rules\n").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        fs::hard_link(r.join("AGENTS.md"), r.join("COPY.md")).expect("ln");
        let e = undo(&r, &dir, false).expect_err("linked");
        assert!(e.message.contains("hard links"), "{}", e.message);
        let _ = fs::remove_dir_all(r);
    }

    /// Whether names that differ only in case are one name where `path` is:
    /// the nearest existing folder on the way answers to its name in the
    /// other case.
    fn case_blind(path: &Path) -> bool {
        path.ancestors()
            .filter(|a| a.exists())
            .find_map(|a| {
                let name = a.file_name()?.to_str()?;
                let flipped: String = name
                    .chars()
                    .map(|c| {
                        if c.is_ascii_lowercase() {
                            c.to_ascii_uppercase()
                        } else {
                            c.to_ascii_lowercase()
                        }
                    })
                    .collect();
                (flipped != name).then(|| same_file(a, &a.with_file_name(&flipped)))
            })
            .unwrap_or(false)
    }

    /// The files in a mirror folder, with their text.
    fn listing(d: &Path) -> Vec<(String, String)> {
        let mut v: Vec<_> = fs::read_dir(d)
            .expect("dir")
            .flatten()
            .map(|e| {
                let text = fs::read_to_string(e.path()).unwrap_or_else(|_| "<dir>".into());
                (e.file_name().to_string_lossy().into_owned(), text)
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn undo_after_a_case_only_rename_over_a_users_file_then_an_edit() {
        let r = root("undocaseedit");
        fs::create_dir_all(r.join(".claude/skills/s")).expect("mkdir");
        fs::write(r.join(".claude/skills/s/notes.md"), "USER").expect("w");
        skill(&r, &[("notes.md", "N1")]);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
        skill(&r, &[("Notes.md", "N2")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
        skill(&r, &[("Notes.md", "N3")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("3");
        undo(&r, &dir, false).expect("undo");
        let left = listing(&r.join(".claude/skills/s"));
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(
            left[0].0.eq_ignore_ascii_case("notes.md") && left[0].1 == "USER",
            "{left:?}"
        );
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_two_records_that_are_one_file_here() {
        // The user's stale `notes.md` (U) goes; they put back `Notes.md`
        // (V), and the next install removes or overwrites that too.
        for overwrite in [false, true] {
            let r = root("undoclash");
            skill(&r, &[("a.md", "a")]);
            let mirror = r.join(".claude/skills/s");
            fs::create_dir_all(&mirror).expect("mkdir");
            fs::write(mirror.join("notes.md"), "U").expect("w");
            let dir = r.join("undo");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
            fs::write(mirror.join("Notes.md"), "V").expect("w");
            if overwrite {
                skill(&r, &[("a.md", "a"), ("Notes.md", "SRC")]);
            }
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
            if case_blind(&mirror) {
                let after = snapshot(&r);
                for dry in [true, false] {
                    let e = undo(&r, &dir, dry).expect_err("one file");
                    assert!(e.message.contains("are one file"), "{}", e.message);
                }
                assert_eq!(snapshot(&r), after);
            } else {
                undo(&r, &dir, false).expect("undo");
                assert_eq!(
                    listing(&mirror),
                    [
                        ("Notes.md".into(), "V".into()),
                        ("notes.md".into(), "U".into())
                    ]
                );
            }
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn undo_never_takes_a_file_install_only_found_for_its_own() {
        let r = root("undofound");
        skill(&r, &[("a.md", "a")]);
        let mirror = r.join(".claude/skills/s");
        fs::create_dir_all(&mirror).expect("mkdir");
        fs::write(mirror.join("notes.md"), "U").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
        fs::write(mirror.join("Notes.md"), "V").expect("w");
        // The next install stops before it writes anything.
        let plan = planned(&r, &DEFAULT_SERVER).expect("plan");
        record_before(&r, &dir, &plan).expect("record");
        let _ = undo(&r, &dir, false);
        let notes: Vec<_> = listing(&mirror)
            .into_iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("notes.md"))
            .collect();
        assert!(notes.iter().any(|(_, t)| t == "V"), "{notes:?}");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_a_file_back_onto_a_users_folder_or_link() {
        let r = root("undosubdir");
        skill(&r, &[("x/a.md", "a folder now")]);
        let mirror = r.join(".claude/skills/s");
        fs::create_dir_all(&mirror).expect("mkdir");
        fs::write(mirror.join("x"), "USER FILE").expect("w");
        fs::write(mirror.join("old.md"), "OLD").expect("w");
        fs::create_dir_all(r.join("docs")).expect("mkdir");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        // An empty folder of the user's in the folder install made.
        fs::create_dir_all(mirror.join("x/sub")).expect("mkdir");
        let after = snapshot(&r);
        for dry in [true, false] {
            let e = undo(&r, &dir, dry).expect_err("subfolder");
            assert!(e.message.contains(".claude/skills/s/x"), "{}", e.message);
        }
        assert_eq!(snapshot(&r), after);
        fs::remove_dir(mirror.join("x/sub")).expect("rmdir");
        // A link to a folder where a removed file goes back.
        std::os::unix::fs::symlink(r.join("docs"), mirror.join("old.md")).expect("ln");
        for dry in [true, false] {
            let e = undo(&r, &dir, dry).expect_err("link");
            assert!(
                e.message.contains(".claude/skills/s/old.md"),
                "{}",
                e.message
            );
        }
        assert!(r.join(".mcp.json").exists(), "nothing was undone");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_skill_with_git_files_installs_without_them() {
        let r = root("skillgit");
        skill(
            &r,
            &[("a.md", "a"), (".git", "gitdir: ../../../.git/modules/s\n")],
        );
        fs::create_dir_all(r.join(".mdkg/skills/t/.git/hooks")).expect("mkdir");
        fs::write(r.join(".mdkg/skills/t/SKILL.md"), "t").expect("w");
        fs::write(r.join(".mdkg/skills/t/.git/hooks/pre-commit"), "x").expect("w");
        install(&r, &DEFAULT_SERVER, false, None).expect("install");
        for m in [".agents/skills", ".claude/skills"] {
            assert!(r.join(m).join("s/a.md").exists());
            assert!(r.join(m).join("t/SKILL.md").exists());
            assert!(!r.join(m).join("s/.git").exists());
            assert!(!r.join(m).join("t/.git").exists());
        }
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_a_mode_change_made_since_install() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("undochmod");
        fs::write(r.join(".mcp.json"), r#"{"mcpServers": {}}"#).expect("w");
        fs::set_permissions(r.join(".mcp.json"), fs::Permissions::from_mode(0o644)).expect("chmod");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        fs::set_permissions(r.join(".mcp.json"), fs::Permissions::from_mode(0o600)).expect("chmod");
        let e = undo(&r, &dir, false).expect_err("chmod");
        assert!(e.message.contains(".mcp.json"), "{}", e.message);
        let m = fs::metadata(r.join(".mcp.json"))
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(m, 0o600);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_keeps_the_specific_hint_of_a_refusal() {
        let r = root("undohint");
        fs::write(r.join("AGENTS.md"), "# Rules\n").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        fs::hard_link(r.join("AGENTS.md"), r.join("COPY.md")).expect("ln");
        let e = undo(&r, &dir, false).expect_err("linked");
        assert!(
            e.message.ends_with("so nothing was undone"),
            "{}",
            e.message
        );
        assert!(
            e.hint.as_deref().is_some_and(|h| h.contains("plain copy")),
            "{:?}",
            e.hint
        );
        let _ = fs::remove_dir_all(r);
    }

    /// Whether the disk under `r` takes `a` and `b` for one name.
    fn one_name_on_disk(r: &Path, a: &str, b: &str) -> bool {
        let d = r.join("names");
        fs::create_dir_all(&d).expect("mkdir");
        fs::write(d.join(a), "").expect("w");
        let one = d.join(b).exists();
        fs::remove_dir_all(d).expect("rm");
        one
    }

    #[test]
    fn undo_refuses_two_unicode_spellings_that_are_one_file_here() {
        for (a, b) in [
            ("\u{c4}.md", "\u{e4}.md"),
            ("caf\u{e9}.md", "cafe\u{301}.md"),
        ] {
            let r = root("undounicode");
            skill(&r, &[("x.md", "x")]);
            let mirror = r.join(".claude/skills/s");
            fs::create_dir_all(&mirror).expect("mkdir");
            fs::write(mirror.join(a), "U").expect("w");
            let dir = r.join("undo");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
            fs::write(mirror.join(b), "V").expect("w");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
            if one_name_on_disk(&r, a, b) {
                let after = snapshot(&r);
                for dry in [true, false] {
                    let e = undo(&r, &dir, dry).expect_err("one file");
                    assert!(e.message.contains("are one file"), "{}", e.message);
                    assert!(e.hint.as_deref().is_some_and(|h| h.contains("objects")));
                }
                assert_eq!(snapshot(&r), after);
                assert!(!r.join(".mdkg-install").exists());
                assert!(fs::read_dir(&r).expect("dir").flatten().all(|e| {
                    !e.file_name()
                        .to_string_lossy()
                        .starts_with(".mdkg-install-")
                }));
            } else {
                undo(&r, &dir, false).expect("undo");
                assert_eq!(fs::read(mirror.join(a)).expect("a"), b"U");
                assert_eq!(fs::read(mirror.join(b)).expect("b"), b"V");
            }
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn undo_after_a_unicode_case_rename() {
        let r = root("undounirename");
        skill(&r, &[("\u{c4}.md", "N1")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
        skill(&r, &[("\u{e4}.md", "N2")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
        skill(&r, &[("\u{c4}.md", "N1")]);
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn install_refuses_to_remove_a_folder_holding_git_files_or_links() {
        for odd in ["git", "link"] {
            let r = root("installodd");
            skill(&r, &[("vendor", "now a file")]);
            let v = r.join(".claude/skills/s/vendor");
            fs::create_dir_all(&v).expect("mkdir");
            fs::write(v.join("lib.md"), "LIB").expect("w");
            if odd == "git" {
                fs::create_dir_all(v.join(".git")).expect("mkdir");
                fs::write(v.join(".git/HEAD"), "ref: refs/heads/main\n").expect("w");
            } else {
                fs::write(r.join("elsewhere"), "E").expect("w");
                std::os::unix::fs::symlink(r.join("elsewhere"), v.join("l")).expect("ln");
            }
            let before = snapshot(&r);
            let dir = r.join("undo");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect_err(odd);
            assert_eq!(snapshot(&r), before, "{odd}");
            assert!(!dir.join("manifest.json").exists());
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn a_mode_that_drifted_then_a_reinstall_still_undoes() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("undodrift");
        let mcp = r.join(".mcp.json");
        fs::write(&mcp, r#"{"mcpServers": {}}"#).expect("w");
        fs::set_permissions(&mcp, fs::Permissions::from_mode(0o644)).expect("chmod");
        skill(&r, &[("a.md", "a")]);
        let dir = r.join("undo");
        let before = snapshot(&r);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
        // A checkout under another umask: same bytes, another mode.
        let f = r.join(".claude/skills/s/a.md");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o664)).expect("chmod");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        // The user's own chmod, then an install that rewrites the file:
        // the mode is theirs to keep.
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("3");
        fs::set_permissions(&mcp, fs::Permissions::from_mode(0o600)).expect("chmod");
        install(&r, &SERVER2, false, Some(&dir)).expect("4");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(fs::read(&mcp).expect("r"), br#"{"mcpServers": {}}"#);
        let m = fs::metadata(&mcp).expect("stat").permissions().mode() & 0o777;
        assert_eq!(m, 0o600);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_stopped_install_still_sees_a_chmod_since() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("undopendmode");
        fs::write(r.join("AGENTS.md"), "# Rules\n").expect("w");
        fs::set_permissions(r.join("AGENTS.md"), fs::Permissions::from_mode(0o644)).expect("chmod");
        let dir = r.join("undo");
        let plan = planned(&r, &DEFAULT_SERVER).expect("plan");
        record_before(&r, &dir, &plan).expect("record");
        apply_all(&r, &plan).expect("apply");
        fs::set_permissions(r.join("AGENTS.md"), fs::Permissions::from_mode(0o600)).expect("chmod");
        let e = undo(&r, &dir, false).expect_err("chmod");
        assert!(e.message.contains("AGENTS.md"), "{}", e.message);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_points_specific_hints_at_undo() {
        let r = root("undohint2");
        fs::write(r.join("AGENTS.md"), "# Rules\n").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        fs::hard_link(r.join("AGENTS.md"), r.join("COPY.md")).expect("ln");
        let e = undo(&r, &dir, false).expect_err("linked");
        let hint = e.hint.unwrap_or_default();
        assert!(hint.ends_with("run install --undo again"), "{hint}");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_refuses_a_file_and_a_file_in_a_folder_of_its_name() {
        // The user's stale file goes; they make a folder of that name (in
        // either case), and the next install removes what's in it too.
        for (file, folder) in [("notes", "notes"), ("Notes", "notes"), ("notes", "Notes")] {
            let r = root("undofilefolder");
            skill(&r, &[("a.md", "a")]);
            let mirror = r.join(".claude/skills/s");
            fs::create_dir_all(&mirror).expect("mkdir");
            fs::write(mirror.join(file), "").expect("w");
            let dir = r.join("undo");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
            fs::create_dir_all(mirror.join(folder)).expect("mkdir");
            fs::write(mirror.join(folder).join(".keep"), "").expect("w");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
            if file == folder || one_name_on_disk(&r, file, folder) {
                let after = snapshot(&r);
                for dry in [true, false] {
                    let e = undo(&r, &dir, dry).expect_err("file and folder");
                    assert!(e.message.contains("needs a folder"), "{}", e.message);
                }
                assert_eq!(snapshot(&r), after);
            } else {
                undo(&r, &dir, false).expect("undo");
                assert!(mirror.join(file).is_file() && mirror.join(folder).join(".keep").is_file());
            }
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn undo_refuses_two_restores_that_a_mirror_link_made_one() {
        let r = root("undomirrorlink");
        skill(&r, &[("a.md", "a")]);
        for (m, text) in [(".agents/skills/s", "X"), (".claude/skills/s", "Y")] {
            fs::create_dir_all(r.join(m)).expect("mkdir");
            fs::write(r.join(m).join("x.md"), text).expect("w");
        }
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        // The user makes one mirror a link to the other.
        fs::remove_dir_all(r.join(".claude/skills")).expect("rm");
        std::os::unix::fs::symlink("../.agents/skills", r.join(".claude/skills")).expect("ln");
        let after = snapshot(&r);
        for dry in [true, false] {
            let e = undo(&r, &dir, dry).expect_err("one file");
            assert!(e.message.contains("x.md"), "{}", e.message);
        }
        assert_eq!(snapshot(&r), after);
        assert!(dir.join("manifest.json").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_hard_link_in_a_mirror_folder_is_another_name() {
        let r = root("undohardname");
        let mirror = r.join(".claude/skills/s");
        fs::create_dir_all(&mirror).expect("mkdir");
        fs::write(mirror.join("a.md"), "U").expect("w");
        skill(&r, &[("a.md", "S")]);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
        fs::hard_link(mirror.join("a.md"), mirror.join("b.md")).expect("ln");
        skill(&r, &[("a.md", "S"), ("b.md", "T")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
        undo(&r, &dir, false).expect("undo");
        // a.md as before install; b.md as the user made it.
        assert_eq!(fs::read(mirror.join("a.md")).expect("a"), b"U");
        assert_eq!(fs::read(mirror.join("b.md")).expect("b"), b"S");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_stopped_installs_own_mode_isnt_taken_for_the_users() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("undopendkeep");
        let mirror = r.join(".claude/skills/s");
        fs::create_dir_all(&mirror).expect("mkdir");
        fs::write(mirror.join("run.sh"), "U").expect("w");
        fs::set_permissions(mirror.join("run.sh"), fs::Permissions::from_mode(0o644))
            .expect("chmod");
        skill(&r, &[("run.sh", "U")]);
        let src = r.join(".mdkg/skills/s/run.sh");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).expect("chmod");
        let dir = r.join("undo");
        let plan = planned(&r, &DEFAULT_SERVER).expect("plan");
        record_before(&r, &dir, &plan).expect("record");
        apply_all(&r, &plan).expect("apply");
        // Stopped before confirming; the source changes, install runs.
        fs::write(&src, "U2").expect("w");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(fs::read(mirror.join("run.sh")).expect("r"), b"U");
        let m = fs::metadata(mirror.join("run.sh"))
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(m, 0o644);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_dry_run_that_cant_check_names_says_so() {
        use std::os::unix::fs::PermissionsExt;
        let (a, b) = ("\u{c4}.md", "\u{e4}.md");
        let r = root("undoreadonly");
        skill(&r, &[("x.md", "x")]);
        let mirror = r.join(".claude/skills/s");
        fs::create_dir_all(&mirror).expect("mkdir");
        fs::write(mirror.join(a), "U").expect("w");
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
        fs::write(mirror.join(b), "V").expect("w");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
        fs::set_permissions(&r, fs::Permissions::from_mode(0o555)).expect("chmod");
        let res = undo(&r, &dir, true);
        fs::set_permissions(&r, fs::Permissions::from_mode(0o755)).expect("chmod");
        let e = res.expect_err("read-only");
        assert!(e.message.contains("check names"), "{}", e.message);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_after_a_case_only_folder_rename_over_a_users_file() {
        let r = root("undodircase");
        fs::create_dir_all(r.join(".claude/skills/s/Dir")).expect("mkdir");
        fs::write(r.join(".claude/skills/s/Dir/a.md"), "USER").expect("w");
        skill(&r, &[("Dir/a.md", "S1")]);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
        skill(&r, &[("dir/a.md", "S1")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
        skill(&r, &[("dir/a.md", "S2")]);
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("3");
        undo(&r, &dir, false).expect("undo");
        let s = r.join(".claude/skills/s");
        let left = listing(&s);
        assert_eq!(left.len(), 1, "{left:?}");
        let sub = s.join(&left[0].0);
        assert_eq!(listing(&sub), [("a.md".into(), "USER".into())]);
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn undo_after_a_case_only_rename_in_mirrors_joined_by_a_link() {
        // The user's file under `.agents`, `.claude/skills` a link to it;
        // a folder (`Dir/` to `dir/`) or a file (`A.md` to `a.md`) renamed
        // in case only, then changed.
        for (old, new) in [("Dir/a.md", "dir/a.md"), ("A.md", "a.md")] {
            let r = root("undolinkcase");
            let user = r.join(".agents/skills/s").join(old);
            fs::create_dir_all(user.parent().expect("p")).expect("mkdir");
            fs::write(&user, "USER").expect("w");
            fs::create_dir_all(r.join(".claude")).expect("mkdir");
            std::os::unix::fs::symlink("../.agents/skills", r.join(".claude/skills")).expect("ln");
            skill(&r, &[(old, "S1")]);
            let dir = r.join("undo");
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("1");
            skill(&r, &[(new, "S1")]);
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("2");
            skill(&r, &[(new, "S2")]);
            install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("3");
            undo(&r, &dir, false).expect("undo");
            let found = fs::read(r.join(".agents/skills/s").join(old))
                .or_else(|_| fs::read(r.join(".agents/skills/s").join(new)))
                .expect("restored");
            assert_eq!(found, b"USER", "{old}");
            assert!(!dir.exists());
            let _ = fs::remove_dir_all(r);
        }
    }

    #[test]
    fn undo_keeps_a_folder_install_made_that_a_restore_lands_in() {
        let r = root("undoprunelink");
        fs::create_dir_all(r.join(".claude/skills/s")).expect("mkdir");
        fs::write(r.join(".claude/skills/s/x.md"), "USER").expect("w");
        skill(&r, &[("x.md", "S")]);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        // The user makes the mirror install didn't make a link to the one it
        // did.
        fs::remove_dir_all(r.join(".claude/skills")).expect("rm");
        std::os::unix::fs::symlink("../.agents/skills", r.join(".claude/skills")).expect("ln");
        undo(&r, &dir, true).expect("dry");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(
            fs::read(r.join(".claude/skills/s/x.md")).expect("r"),
            b"USER"
        );
        assert!(!dir.exists());
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn undo_never_deletes_through_a_retargeted_skill_folder() {
        // Codex's pass of the audit (2026-10-22): the files at the link's
        // target match what install wrote, so undo took them for its own.
        let r = root("undoretarget");
        skill(&r, &[("a.md", "a")]);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        fs::create_dir_all(r.join("docs")).expect("mkdir");
        for f in ["SKILL.md", "a.md"] {
            fs::copy(r.join(".agents/skills/s").join(f), r.join("docs").join(f)).expect("cp");
        }
        fs::remove_dir_all(r.join(".agents/skills/s")).expect("rm");
        std::os::unix::fs::symlink("../../docs", r.join(".agents/skills/s")).expect("ln");
        let before = contents(&r.join("docs"));
        for dry in [true, false] {
            let e = undo(&r, &dir, dry).expect_err("retargeted");
            assert!(
                e.message.contains("is under the link .agents/skills/s"),
                "{}",
                e.message
            );
        }
        assert_eq!(contents(&r.join("docs")), before);
        assert!(dir.join("manifest.json").exists());
        let _ = fs::remove_dir_all(r);
    }

    #[cfg(unix)]
    #[test]
    fn undo_never_deletes_through_a_folder_swapped_after_its_checks() {
        let r = root("undorace");
        let outside = root("undorace-outside");
        skill(&r, &[("a.md", "a")]);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        // What the mirror holds, outside the project.
        for f in ["SKILL.md", "a.md"] {
            fs::copy(r.join(".agents/skills/s").join(f), outside.join(f)).expect("cp");
        }
        let before = contents(&outside);
        let (at, to) = (r.join(".agents/skills/s"), outside.clone());
        on_apply(move || {
            fs::remove_dir_all(&at).expect("rm");
            std::os::unix::fs::symlink(&to, &at).expect("ln");
        });
        undo(&r, &dir, false).expect_err("swapped");
        assert_eq!(contents(&outside), before);
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(outside);
    }

    #[test]
    fn undo_after_a_skill_file_is_renamed_in_case_only() {
        let r = root("undocase");
        skill(&r, &[("a.md", "a")]);
        let before = snapshot(&r);
        let dir = r.join("undo");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("install");
        let src = r.join(".mdkg/skills/s");
        fs::rename(src.join("a.md"), src.join("tmp.md")).expect("mv");
        fs::rename(src.join("tmp.md"), src.join("A.md")).expect("mv");
        install(&r, &DEFAULT_SERVER, false, Some(&dir)).expect("again");
        fs::rename(src.join("A.md"), src.join("tmp.md")).expect("mv");
        fs::rename(src.join("tmp.md"), src.join("a.md")).expect("mv");
        undo(&r, &dir, false).expect("undo");
        assert_eq!(snapshot(&r), before);
        let _ = fs::remove_dir_all(r);
    }
}
