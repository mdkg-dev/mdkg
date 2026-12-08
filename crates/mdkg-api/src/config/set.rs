//! `config set` and `config unset` (`config.set`, `config.unset`): change
//! one key of the committed project config through mdkg's own writer, as
//! operations in a folder, so the CLI, MCP and an in-process host share
//! one implementation.
//!
//! In ref mode the change is published on the graph ref by the graph
//! writer (`prepare_record_publish`: the exclusive lock, a pending intent
//! and its replay, the compare-and-swap with a rebuild on a newer tip). In
//! checkout mode it's committed in the checkout the committed config is
//! read from, as `agents edit` commits a definition. Either way the file
//! is held by an exclusive lease for the change, taken and released here
//! when the actor doesn't already hold one.
//!
//! A candidate config must pass the rules `doctor` and `validate` apply to
//! a committed one (the config parser, then doctor's config check), and
//! its key must be one this build knows, so nothing set here leaves a
//! config other commands refuse.

use std::path::Path;

use mdkg_format::program::BIN;
use mdkg_format::settings::{self, Input, Layer, Origin, edit};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::GraphRef as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::leases::repo::Repo;
use crate::shown::shown;
use crate::store::{git_error, store_error};
use crate::{Call, Report};

mod layout;
pub(crate) mod projection;

/// The project config, repository-relative at the graph root.
pub const CONFIG: &str = ".mdkg/config.json";

/// What a change does to the key.
#[derive(Debug, Clone, Copy)]
pub enum Change<'a> {
    /// Set it to this value as the command line gives it: JSON, or a bare
    /// word taken as a string.
    Set(&'a str),
    Unset,
    /// Set it to the value worked out from the committed config as it is
    /// read under the config's lease (`context pin`): the commit it's read
    /// at ([`At`]), and the config.
    Compute(&'a Computed<'a>),
}

/// The commit a [`Change::Compute`] reads the config at, for reading the
/// rest of the graph at the same commit.
#[derive(Debug, Clone, Copy)]
pub struct At<'a> {
    /// The checkout's top, whose repository holds the commit.
    pub top: &'a Path,
    pub commit: &'a str,
    /// The graph's root in the repository (`""` for the root graph).
    pub graph_root: &'a str,
}

/// Generated graph files to publish atomically with a computed setting.
pub(crate) type Files<'a> =
    dyn Fn(&At<'_>, &Repo, &Value) -> Result<Vec<projection::Edit>, GraphError> + 'a;

pub(crate) type ComputeValue<'a> = dyn Fn(&At<'_>, &Value) -> Result<Value, GraphError> + 'a;

pub(crate) use projection::{DirId, Redirect};

/// Dynamic commit metadata (`(subject, trailers)`) resolved after `value` runs
/// under the writer lock so a tip-advanced or retried write always records the
/// exact subject and trailers matching the locked mutation.
pub(crate) type CommitMeta<'a> = dyn Fn() -> (String, Vec<(String, String)>) + 'a;

/// A [`Change::Compute`]: its single-line commit subject, optional trailers,
/// optional locked-commit metadata provider, optional exact-parent guard (for
/// whole-tree mutations such as `context prune` that must never silently CAS
/// rebuild onto a newer tip), optional new value at the key (`None` publishes
/// only generated files and preserves even an absent key), and optional
/// generated graph files to publish in the same expected-base commit.
pub struct Computed<'a> {
    pub message: String,
    pub(crate) trailers: Vec<(String, String)>,
    pub(crate) meta: Option<&'a CommitMeta<'a>>,
    pub(crate) exact_parent: bool,
    pub value: Option<&'a ComputeValue<'a>>,
    pub(crate) files: Option<&'a Files<'a>>,
}

impl std::fmt::Debug for Computed<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Computed")
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

/// `config set`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetRequest {
    /// A dotted path (`coordination.messages.ack_grace_days`) or a JSON
    /// pointer (`/coordination/messages/ack_grace_days`).
    pub key: String,
    /// The new value, as JSON text; a bare word is taken as a string.
    pub value: String,
    /// Show the change, without claiming, writing or committing.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub dry_run: bool,
}

/// `config unset`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnsetRequest {
    /// A dotted path or a JSON pointer.
    pub key: String,
    /// Show the change, without claiming, writing or committing.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub dry_run: bool,
}

/// A change of the committed config.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SetData {
    /// The key as given: a dotted path or a JSON pointer.
    pub key: String,
    /// The same key as a JSON pointer.
    pub pointer: String,
    /// The committed value before the change; null when the key was
    /// absent. Credential-like values are hidden, as `config show` hides
    /// them.
    pub old: Option<Value>,
    /// The value after it; null when the key is (now) absent.
    pub new: Option<Value>,
    /// Whether the config changes. A change to the value it already has
    /// commits nothing.
    pub changed: bool,
    /// `--dry-run`: nothing was claimed, written or committed.
    pub dry_run: bool,
    /// The change to the config's JSON, as `-`/`+` lines around the
    /// changed ones, with the same values hidden.
    pub diff: String,
    /// The commit the change was read from.
    pub base: String,
    /// The commit that made the change; null for a dry run or no change.
    pub commit: Option<String>,
    /// In ref mode, the graph ref the change is published on; null in
    /// checkout mode.
    pub graph_ref: Option<String>,
    /// The config's repository-relative path.
    pub path: String,
    /// The changesets the change was recorded as.
    pub changesets: Vec<String>,
}

/// The `config.set` operation, in its folder ([`Call::folder`]).
pub(crate) fn set_op(call: &Call, req: &SetRequest) -> Report<SetData> {
    run(call, &req.key, &Change::Set(&req.value), req.dry_run)
}

/// The `config.unset` operation, in its folder.
pub(crate) fn unset_op(call: &Call, req: &UnsetRequest) -> Report<SetData> {
    run(call, &req.key, &Change::Unset, req.dry_run)
}

/// A key's object path, as `settings::edit` reads it: a JSON pointer when
/// it starts with `/`, else dotted names.
fn parts(key: &str) -> Result<Vec<String>, GraphError> {
    let fail = || {
        GraphError::failure(
            Code::ConfigInvalid,
            "the key must be a dotted object path or a JSON pointer",
        )
    };
    if key.is_empty() || key.len() > 4096 || key.chars().any(char::is_control) {
        return Err(fail());
    }
    let parts = if let Some(pointer) = key.strip_prefix('/') {
        pointer
            .split('/')
            .map(|part| {
                let mut out = String::new();
                let mut chars = part.chars();
                while let Some(c) = chars.next() {
                    out.push(if c == '~' {
                        match chars.next() {
                            Some('0') => '~',
                            Some('1') => '/',
                            _ => return Err(fail()),
                        }
                    } else {
                        c
                    });
                }
                Ok(out)
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        key.split('.').map(str::to_owned).collect()
    };
    if parts.iter().any(String::is_empty) || parts.len() > settings::MAX_DEPTH {
        return Err(fail());
    }
    Ok(parts)
}

fn pointer(parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| format!("/{}", p.replace('~', "~0").replace('/', "~1")))
        .collect()
}

/// Sections whose whole content this build's readers own, so any key under
/// them is known: their readers check what they need.
const OPEN_SECTIONS: &[&str] = &[
    "affected",
    "agents",
    "archive",
    "bundles",
    "capabilities",
    "context",
    "customization",
    "db",
    "index",
    "orchestration",
    "pack",
    "projections",
    "root_required",
    "subgraphs",
    "telemetry",
    "templates",
    "tool",
    "work",
    "workspaces",
];

/// `coordination`'s known settings: the mail settings, and the lease policy
/// and authority, whose parser checks what's under them.
fn known_coordination(rest: &[String]) -> bool {
    match rest.first().map(String::as_str) {
        None => true,
        Some("leases" | "lease_authority") => true,
        Some("messages") => match rest.get(1).map(String::as_str) {
            None => true,
            Some("retention" | "ack_grace_days" | "human_hold_days") => rest.len() == 2,
            Some(_) => false,
        },
        Some("reviews") => match rest.get(1).map(String::as_str) {
            None => true,
            Some("routing_mailboxes" | "round_cap") => rest.len() == 2,
            Some(_) => false,
        },
        Some("close") => match rest.get(1).map(String::as_str) {
            None => true,
            Some("blocking_severity") => rest.len() == 2,
            Some(_) => false,
        },
        Some(_) => false,
    }
}

/// Whether `parts` names a setting this build knows: one the committed
/// config already has, one the built-in defaults have, or one in a section
/// this build reads.
fn known(parts: &[String], before: &Value, defaults: &Value) -> bool {
    let at = pointer(parts);
    if before.pointer(&at).is_some() || defaults.pointer(&at).is_some() {
        return true;
    }
    match parts[0].as_str() {
        "coordination" => known_coordination(&parts[1..]),
        top => OPEN_SECTIONS.contains(&top),
    }
}

/// Every key `value` sets at `parts`, itself included, for [`known`]: a
/// whole object set at once is checked key by key.
fn unknown_key(
    parts: &mut Vec<String>,
    value: &Value,
    before: &Value,
    defaults: &Value,
) -> Option<String> {
    if !known(parts, before, defaults) {
        return Some(parts.join("."));
    }
    if let Value::Object(map) = value {
        for (k, v) in map {
            parts.push(k.clone());
            let found = unknown_key(parts, v, before, defaults);
            parts.pop();
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

fn settings_error(error: settings::Error) -> GraphError {
    GraphError::failure(
        match error.kind {
            settings::ErrorKind::Invalid => Code::ConfigInvalid,
            settings::ErrorKind::Read | settings::ErrorKind::TooLarge => Code::ConfigUnreadable,
        },
        error.to_string(),
    )
    .at(CONFIG, None)
}

/// The rules a committed config must pass: `validate`'s parser, then
/// `doctor`'s config check (the graph id, `work.committed`, the mail
/// settings' ranges, the launcher's names, the projections).
pub fn check(value: &Value) -> Result<(), GraphError> {
    let parsed =
        mdkg_graph::config::from_snapshot(value.clone()).map_err(|e| e.at(CONFIG, None))?;
    let (check, _) =
        crate::doctor::judge_config(Ok(parsed), value.clone(), Some(Ok(value.clone())), None);
    if check.status == crate::doctor::Status::Error {
        return Err(GraphError::failure(Code::ConfigInvalid, check.summary).at(CONFIG, None));
    }
    Ok(())
}

/// The shape of the run policy of every agent a change under `agents`
/// reaches ([`mdkg_session::policy_shape`]), so a value of the wrong shape
/// (`env.inherit: "sometimes"`) is refused now, not at the next start:
/// `agents.defaults` (or the whole section) reaches every agent. What only
/// a launcher can judge (an `env.allow` name it never passes) is its to
/// refuse, when `agents up` reads the policy.
/// Only what the change breaks is refused: an agent whose policy was
/// already refused before it (a config broken by hand or an older build)
/// doesn't block a change, so `agents.defaults` and `agents.<name>` can
/// each be fixed while the other is still bad.
fn check_agents(parts: &[String], before: &Value, after: &Value) -> Result<(), GraphError> {
    if parts[0] != "agents" {
        return Ok(());
    }
    // The committed layer defines agents, so `agents` and each entry the
    // change touches must be objects, as the runtime's authority check
    // requires. A `null` hides an inherited agent only in the user and
    // local layers, which this command doesn't write.
    let invalid =
        |message: String| Err(GraphError::failure(Code::ConfigInvalid, message).at(CONFIG, None));
    match after.get("agents") {
        None | Some(Value::Object(_)) => {}
        Some(_) => return invalid("agents must be an object".to_owned()),
    }
    let entries = |doc: &Value| doc.get("agents").and_then(Value::as_object).cloned();
    let (old_entries, new_entries) = (entries(before), entries(after));
    for (name, entry) in new_entries.iter().flatten() {
        if name == "defaults" || entry.is_object() {
            continue;
        }
        if old_entries.as_ref().and_then(|o| o.get(name)) != Some(entry) {
            return invalid(format!("agent {name}: definition must be an object"));
        }
    }
    let mut names: Vec<String> = match parts.get(1).map(String::as_str) {
        None | Some("defaults") => after
            .get("agents")
            .and_then(Value::as_object)
            .map(|a| a.keys().filter(|k| *k != "defaults").cloned().collect())
            .unwrap_or_default(),
        Some(name) => vec![name.to_owned()],
    };
    // `defaults` alone, as an agent the config doesn't name sees it.
    names.push("defaults".to_owned());
    for name in &names {
        if let Err(e) = mdkg_session::policy_shape::check(after, name)
            && mdkg_session::policy_shape::check(before, name).is_ok()
        {
            return Err(GraphError::failure(Code::ConfigInvalid, e.message).at(CONFIG, None));
        }
    }
    Ok(())
}

/// A `telemetry` change `agents up` would refuse or ignore is refused
/// here, at set time, rather than when the supervisor next starts: the
/// committed config may name only a file under the run folder.
fn check_telemetry(parts: &[String], after: &Value) -> Result<(), GraphError> {
    if parts[0] != "telemetry" {
        return Ok(());
    }
    let invalid =
        |message: String| GraphError::failure(Code::ConfigInvalid, message).at(CONFIG, None);
    match mdkg_session::otlp::from_config(after) {
        Err(e) => Err(invalid(e.message)),
        Ok(Some(export)) if export.path.is_absolute() => Err(invalid(format!(
            "telemetry.otlp_file {} must be relative in the committed config (under the run folder); set an absolute file in your user config",
            export.path.display()
        ))),
        Ok(_) => Ok(()),
    }
}

/// A change worked out on the committed bytes.
pub(crate) struct Applied {
    pub(crate) parts: Vec<String>,
    /// Where `old` and `new` are read: the key's pointer.
    pub(crate) at: String,
    pub(crate) before: Value,
    pub(crate) after: Value,
    /// The file's new bytes; empty when nothing changes.
    pub(crate) bytes: Vec<u8>,
}

impl Applied {
    pub(crate) fn changed(&self) -> bool {
        self.before != self.after
    }
}

/// Works `change` out on the committed config `before`, refusing an
/// unknown key, a value that isn't valid JSON, and a result that breaks a
/// config rule.
pub(crate) fn apply(
    at: &At<'_>,
    before: &[u8],
    key: &str,
    change: &Change<'_>,
) -> Result<Applied, GraphError> {
    let origin = Origin::file(Layer::Project, CONFIG);
    let input = Input::parse(origin.clone(), before).map_err(settings_error)?;
    let mut parts = parts(key)?;
    if matches!(
        parts[0].as_str(),
        "schema_version" | "format_version" | "graph_id"
    ) {
        return Err(GraphError::failure(
            Code::ConfigInvalid,
            format!(
                "{} is the graph's identity, which init and migrate manage",
                parts[0]
            ),
        ));
    }
    if parts[0] == "work"
        && matches!(
            parts.get(1).map(String::as_str),
            Some("location" | "committed")
        )
    {
        return Err(work_location_error());
    }
    let defaults = settings::defaults().map_err(settings_error)?.value;
    let set = |value: Value| -> Result<Value, GraphError> {
        if let Some(unknown) = unknown_key(&mut parts.clone(), &value, &input.value, &defaults) {
            return Err(unknown_error(&unknown));
        }
        Ok(edit::set(&input, key, value).map_err(settings_error)?.value)
    };
    let candidate = match change {
        Change::Set(text) => set(edit::value(&origin, text).map_err(|e| {
            GraphError::failure(Code::UsageBadValue, e.to_string())
                .with_hint("give a JSON value; quote a string that looks like a number")
        })?)?,
        Change::Compute(computed) => match computed.value {
            Some(value) => set(value(at, &input.value)?)?,
            None => input.value.clone(),
        },
        Change::Unset => {
            if !known(&parts, &input.value, &defaults) {
                return Err(unknown_error(&parts.join(".")));
            }
            let mut value = input.value.clone();
            let last = parts.pop().expect("a key has a name");
            if let Some(Value::Object(map)) = value.pointer_mut(&pointer(&parts)) {
                map.remove(&last);
            }
            parts.push(last);
            value
        }
    };
    // A whole `work` set or unset may not move the work either.
    if work_location(&input.value) != work_location(&candidate) {
        return Err(work_location_error());
    }
    let at = pointer(&parts);
    let applied = Applied {
        before: input.value,
        after: candidate,
        bytes: Vec::new(),
        parts,
        at,
    };
    if !applied.changed() {
        return Ok(applied);
    }
    check(&applied.after)?;
    check_agents(&applied.parts, &applied.before, &applied.after)?;
    check_telemetry(&applied.parts, &applied.after)?;
    crate::mail::overdue::check_mail_config(&applied.parts, &applied.after)?;
    // Only the key's own text changes, so the rest of the file keeps its
    // layout and a branch that changed another key merges cleanly.
    let bytes = layout::splice(before, &applied.parts, &applied.after).map_err(|why| {
        GraphError::failure(
            Code::ConfigInvalid,
            format!("the change can't be made in place in {CONFIG}, so nothing was written: {why}"),
        )
        .at(CONFIG, None)
        .with_hint("make the change by hand in the file and commit it")
    })?;
    if bytes.len() as u64 > settings::MAX_BYTES {
        return Err(GraphError::failure(
            Code::ConfigInvalid,
            "the changed config would exceed the 1 MiB limit",
        ));
    }
    Ok(Applied { bytes, ..applied })
}

/// Where work is kept: `work.location`, or its `work.committed` alias.
/// The storage `work` selects, with the legacy alias read as the location
/// it names (`definitions` is `git`, `none` is `local`), so a change that
/// only respells it isn't a move. An unset location stays unset: its
/// default isn't assumed here.
fn work_location(config: &Value) -> Option<Value> {
    if let Some(location) = config.pointer("/work/location") {
        return Some(location.clone());
    }
    config
        .pointer("/work/committed")
        .map(|alias| match alias.as_str() {
            Some("definitions") => Value::from("git"),
            Some("none") => Value::from("local"),
            _ => alias.clone(),
        })
}

/// Moving work between git and local storage moves its nodes too, which
/// `work localize` does; a config edit alone would hide them.
fn work_location_error() -> GraphError {
    GraphError::failure(
        Code::ConfigInvalid,
        "work.location (and its work.committed alias) says where work nodes are kept; \
         changing it alone would hide the nodes kept in the other place",
    )
    .with_hint(format!(
        "in a checkout, `{} work localize --dry-run` moves shared work out of git; \
         mdkg has no command that moves work back into git, and none that moves \
         work on a graph ref",
        BIN
    ))
}

fn unknown_error(key: &str) -> GraphError {
    GraphError::failure(
        Code::ConfigInvalid,
        format!("{} isn't a setting this build knows", shown(key)),
    )
    .with_hint(format!(
        "check the key's spelling; `{} config show` lists the settings in effect",
        BIN
    ))
}

/// The change as `-`/`+` lines of the pretty-printed config, between the
/// lines both sides share, with credential-like values hidden.
pub(crate) fn diff(before: &Value, after: &Value) -> String {
    let shown = |v: &Value| {
        let mut v = v.clone();
        let _ = crate::redact::redact_display(&mut v, "");
        serde_json::to_string_pretty(&v).unwrap_or_default()
    };
    let (a, b) = (shown(before), shown(after));
    let (a, b): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    if head == a.len() && head == b.len() {
        return String::new();
    }
    let mut out = format!("--- a/{CONFIG}\n+++ b/{CONFIG}\n");
    let context = 3;
    for line in &a[head.saturating_sub(context)..head] {
        out.push_str(&format!(" {line}\n"));
    }
    for line in &a[head..a.len() - tail] {
        out.push_str(&format!("-{line}\n"));
    }
    for line in &b[head..b.len() - tail] {
        out.push_str(&format!("+{line}\n"));
    }
    for line in &a[a.len() - tail..(a.len() - tail + context).min(a.len())] {
        out.push_str(&format!(" {line}\n"));
    }
    out
}

/// The value at `at` as `config show` shows it: the whole document is
/// redacted first, so a value hidden for its key's name (or a parent's) is
/// hidden here too.
fn shown_value(document: &Value, at: &str) -> Option<Value> {
    let mut document = document.clone();
    let renames = crate::redact::redact_display(&mut document, "");
    document.pointer(&renames.pointer(at)).cloned()
}

/// `config set` / `config unset` in the call's folder: a dry run reads the
/// committed config where every command reads it; a change records it.
/// What the graph binding and the store raise goes after the report's own
/// diagnostics, as the CLI prints its notices.
pub(crate) fn run(call: &Call, key: &str, change: &Change<'_>, dry_run: bool) -> Report<SetData> {
    run_at(call, None, key, change, dry_run)
}

/// [`run`] with an optional [`Redirect`] binding the target checkout's
/// repository/worktree identity and preserving the caller's actor.
pub(crate) fn run_at(
    call: &Call,
    redirect: Option<&Redirect>,
    key: &str,
    change: &Change<'_>,
    dry_run: bool,
) -> Report<SetData> {
    let mut notices = Vec::new();
    let result = (|| {
        // The pins change only through `context pin` and `unpin`, which
        // check each one (a person's is their ruling): refused before
        // anything is opened. The limits stay settable.
        if !matches!(change, Change::Compute(_)) && crate::context::reaches_pins(&parts(key)?) {
            return Err(crate::context::pins_by_command());
        }
        if let Some(target) = redirect {
            projection::verify_redirect(target)?;
        }
        let root = redirect.map_or_else(|| call.folder(), |r| r.root.as_path());
        let ref_top = super::ref_mode_root(root)?;
        if let Some(top) = &ref_top {
            super::check_ref_root_folder(top)?;
        }
        if dry_run {
            return preview(call, root, ref_top.as_deref(), key, change);
        }
        record(call, root, redirect, key, change, &mut notices)
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report
}

/// The report of `applied`, read at `base`; `made` is the commit and the
/// changesets that made the change, when one was made.
fn data(
    key: &str,
    applied: Applied,
    base: String,
    made: Option<(String, Vec<String>)>,
    graph_ref: Option<String>,
    path: String,
    dry_run: bool,
) -> SetData {
    let (commit, changesets) = match made {
        Some((commit, changesets)) => (Some(commit), changesets),
        None => (None, Vec::new()),
    };
    SetData {
        key: key.to_owned(),
        changed: applied.changed(),
        diff: diff(&applied.before, &applied.after),
        old: shown_value(&applied.before, &applied.at),
        new: shown_value(&applied.after, &applied.at),
        pointer: pointer(&applied.parts),
        dry_run,
        base,
        commit,
        graph_ref,
        path,
        changesets,
    }
}

/// `--dry-run`: the committed config read where every command reads it,
/// with no lock, lease, replay or write.
fn preview(
    call: &Call,
    root: &Path,
    ref_top: Option<&Path>,
    key: &str,
    change: &Change<'_>,
) -> Result<Report<SetData>, GraphError> {
    let read_at = ref_top.unwrap_or(root);
    let authority = mdkg_session::orchestration::config_authority(read_at)
        .map_err(mdkg_session::RunError::into_graph_error)?;
    let (bytes, path, prefix) = match ref_top {
        Some(top) => {
            let file = mdkg_graph::committed::config_file_if_present_dir(
                top,
                &authority.commit,
                "",
                mdkg_graph::committed::DEFAULT_DIR,
            )?
            .ok_or_else(|| {
                GraphError::failure(Code::ConfigMissing, "the graph ref has no committed config")
            })?;
            (file.bytes, file.path, String::new())
        }
        None => {
            let repo = open_repo(call, root)?;
            let (bytes, scope) = checkout_bytes(&repo, &authority, false)?;
            (bytes, scope, repo.prefix.clone())
        }
    };
    let at = At {
        top: read_at,
        commit: &authority.commit,
        graph_root: prefix.trim_end_matches('/'),
    };
    let applied = apply(&at, &bytes, key, change)?;
    Ok(Report::ok(data(
        key,
        applied,
        authority.commit,
        None,
        authority.graph_ref,
        path,
        true,
    )))
}

/// Checkout mode: this checkout's committed config, which must be the one
/// every command reads (no other registered graph checkout) and must have
/// no uncommitted change, which a commit of the file would carry along.
fn checkout_bytes(
    repo: &Repo,
    authority: &mdkg_graph::graphref::Authority,
    native: bool,
) -> Result<(Vec<u8>, String), GraphError> {
    use mdkg_coord_sqlite::git;
    let head = git::head(&repo.top).map_err(git_error)?;
    if head.commit != authority.commit || !reads_here(repo, &authority.source)? {
        return Err(GraphError::failure(
            Code::ConfigInvalid,
            format!(
                "the committed config is read from {}, not this checkout's HEAD",
                shown(&authority.source)
            ),
        )
        .with_hint(format!(
            "run `{} config set` in the registered graph checkout",
            BIN
        )));
    }
    let scope = repo.leaf(CONFIG)?;
    if native {
        projection::require_clean_index(&repo.top, &[scope.as_str()])?;
    } else if let Some(flag) = index_flag(&repo.top, scope.as_str())? {
        // The hint's command names the path only when it needs no shell
        // quoting (as coord's release hints do), and `<path>` otherwise;
        // the path is relative to the repository's top, where it runs.
        let path = scope.as_str();
        let arg = shell_word(path);
        return Err(GraphError::conflict(
            Code::ConfigInvalid,
            format!(
                "{} is marked {flag} in the index, so Git can't show whether it has \
                 uncommitted changes",
                shown(path)
            ),
        )
        .with_hint(format!(
            "clear the flag from the repository's top with \
             `git update-index --no-{flag} -- {arg}`, then retry"
        )));
    }
    if !native
        && (!git::unchanged_since_head(&repo.top, scope.as_str()).map_err(git_error)?
            || !staged_as_head(&repo.top, scope.as_str())?)
    {
        return Err(GraphError::conflict(
            Code::ConfigInvalid,
            format!(
                "{} has uncommitted changes, which a commit of it would carry along",
                shown(scope.as_str())
            ),
        )
        .with_hint("commit or restore them first"));
    }
    let path = repo.root.join(CONFIG);
    let bytes = read_regular(&path)?;
    // Git's index flags (assume-unchanged, skip-worktree) and stat cache
    // can report an edited file clean, so the working bytes must also be
    // the committed blob's, compared directly.
    let committed = mdkg_graph::committed::config_file_if_present_dir(
        &repo.top,
        &authority.commit,
        repo.prefix.trim_end_matches('/'),
        mdkg_graph::committed::DEFAULT_DIR,
    )?;
    if committed.is_none_or(|file| !same_text(&file.bytes, &bytes)) {
        return Err(GraphError::conflict(
            Code::ConfigInvalid,
            format!(
                "{} has uncommitted changes, which a commit of it would carry along",
                shown(scope.as_str())
            ),
        )
        .with_hint("commit or restore them first"));
    }
    Ok((bytes, scope.to_string()))
}

/// Whether `working` is the committed blob as checked out: the same bytes,
/// or git's line-ending conversion of them (`core.autocrlf`, `eol=crlf`),
/// which turns each LF of an LF-only blob into CRLF.
fn same_text(committed: &[u8], working: &[u8]) -> bool {
    if committed == working {
        return true;
    }
    if committed.contains(&b'\r') {
        return false;
    }
    // The whole file converted: every LF written as CRLF, nothing else.
    let mut converted = Vec::with_capacity(committed.len() * 2);
    for &b in committed {
        if b == b'\n' {
            converted.push(b'\r');
        }
        converted.push(b);
    }
    converted == working
}

/// `path` as a shell word when it needs no quoting, and `<path>` when it
/// does, so a hint's command never runs what a folder name holds.
fn shell_word(path: &str) -> &str {
    let plain = !path.is_empty()
        && !path.starts_with('-')
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'));
    if plain { path } else { "<path>" }
}

/// Whether the index marks `path` assume-unchanged or skip-worktree. Git
/// then neither reports nor stages its working file, so a commit of it
/// would silently commit nothing.
fn index_flag(top: &Path, path: &str) -> Result<Option<&'static str>, GraphError> {
    let spec = format!(":(literal){path}");
    let out = mdkg_git::command(top)
        .args(["ls-files", "-v", "-z", "--", &spec])
        .run(None)
        .map_err(git_error)?;
    if !out.status.success() {
        return Err(GraphError::failure(
            Code::ConfigUnreadable,
            format!("can't read the index entry of {path}"),
        ));
    }
    // `ls-files -v` tags a skip-worktree entry `S` and an
    // assume-unchanged one in lowercase (`s` with both set). One flag is
    // named at a time; once it is cleared, a retry names the other.
    Ok(match out.stdout.first() {
        Some(b'S') => Some("skip-worktree"),
        Some(tag) if tag.is_ascii_lowercase() => Some("assume-unchanged"),
        _ => None,
    })
}

/// Puts the index entry of `path` back to HEAD's.
fn unstage(top: &Path, path: &str) -> Result<(), String> {
    let spec = format!(":(literal){path}");
    let out = mdkg_git::command(top)
        .args(["reset", "--quiet", "HEAD", "--", &spec])
        .run(None)
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// Stages `path` as `git add` would, for the `config-staged` faults only
/// (debug builds); `lock` then leaves `index.lock` behind, as a git that
/// can't write the index would.
fn stage_for_test(top: &Path, path: &str, lock: bool) {
    let spec = format!(":(literal){path}");
    let _ = mdkg_git::command(top).args(["add", "--", &spec]).run(None);
    if lock
        && let Ok(out) = mdkg_git::command(top)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index.lock",
            ])
            .run(None)
    {
        let lock = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let _ = std::fs::write(lock, b"");
    }
}

/// Whether the index holds `path` as HEAD does. The working-tree check
/// alone misses a staged edit whose file was put back, which a commit of
/// the file would replace.
fn staged_as_head(top: &Path, path: &str) -> Result<bool, GraphError> {
    let spec = format!(":(literal){path}");
    let out = mdkg_git::command(top)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--cached",
            "--quiet",
            "HEAD",
            "--",
            &spec,
        ])
        .run(None)
        .map_err(git_error)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(GraphError::failure(
            Code::ConfigUnreadable,
            format!("can't tell whether {path} is staged"),
        )),
    }
}

/// Whether checkout-mode `source` is this checkout: the invoking HEAD
/// (`checkout:HEAD@…`, no registered graph checkout), or the registered
/// one (`checkout:worktrees/<admin>/HEAD@…`) when that is this worktree's
/// own git folder. A sibling at the same commit isn't it.
fn reads_here(repo: &Repo, source: &str) -> Result<bool, GraphError> {
    let Some((name, _)) = source
        .strip_prefix("checkout:")
        .and_then(|s| s.rsplit_once('@'))
    else {
        return Ok(false);
    };
    if name == "HEAD" {
        return Ok(true);
    }
    let Some(admin) = name
        .strip_prefix("worktrees/")
        .and_then(|n| n.strip_suffix("/HEAD"))
    else {
        return Ok(false);
    };
    let checkout = mdkg_git::checked_worktree(&repo.top)
        .map_err(|e| GraphError::failure(Code::ConfigUnreadable, e.to_string()))?;
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    Ok(canonical(&checkout.git_dir) == canonical(&checkout.common.join("worktrees").join(admin)))
}

/// The file's bytes, refusing a link or anything but a regular file.
fn read_regular(path: &Path) -> Result<Vec<u8>, GraphError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => (),
        Ok(_) => {
            return Err(GraphError::failure(
                Code::ConfigUnreadable,
                "the config must be a regular file",
            ));
        }
        Err(_) => {
            return Err(GraphError::failure(
                Code::ConfigMissing,
                "there is no committed config here",
            ));
        }
    }
    let bytes = mdkg_git::read_capped(path, settings::MAX_BYTES + 1)
        .map_err(|e| GraphError::failure(Code::ConfigUnreadable, e.to_string()))?;
    if bytes.len() as u64 > settings::MAX_BYTES {
        return Err(GraphError::failure(
            Code::ConfigUnreadable,
            "the config exceeds the 1 MiB limit",
        ));
    }
    Ok(bytes)
}

/// The repository holding `root`, opened with the call's git config files
/// and this program's merge driver.
fn open_repo(call: &Call, root: &Path) -> Result<Repo, GraphError> {
    Repo::open(
        root,
        call.inputs.git_config_files.as_deref(),
        merge_driver(call),
    )
}

/// The host's own merge driver command ([`crate::Options::merge_driver`]),
/// as the lease operations name it; `None` when the host gave none.
fn merge_driver(call: &Call) -> Option<String> {
    call.host()
        .merge_driver
        .as_deref()
        .and_then(Path::to_str)
        .map(mdkg_git::merge::driver_command)
}

/// Whether `after` changes any authority field of the agent entry `before`
/// (`env`, `policy.env`, `sandbox`, `approvals`): fields a person changes
/// outside any agent turn.
pub fn authority_fields_changed(before: &Value, after: &Value) -> bool {
    ["/env", "/policy/env"]
        .iter()
        .any(|at| before.pointer(at) != after.pointer(at))
        // Definition uses Option<String> for native overrides: JSON null
        // and omission both mean no override, and serialization omits None.
        || ["/sandbox", "/approvals"].iter().any(|at| {
            before.pointer(at).filter(|v| !v.is_null())
                != after.pointer(at).filter(|v| !v.is_null())
        })
}

/// The refusal of an authority-field change made inside an agent turn;
/// `why` is the turn check's reason.
pub fn authority_field_refused(why: &str) -> GraphError {
    crate::leases::graph::graph_error(
        "authority.field_in_turn",
        "env, sandbox and approvals fields cannot be changed inside an agent turn",
    )
    .with_hint(format!(
        "a person changes these fields outside any agent turn, in their own terminal; \
         turn check: {why}"
    ))
}

/// Refuses an authority-field change from inside an agent turn: the full
/// proposed config is compared, so replacing or removing any parent can't
/// evade the check. An ordinary edit or an identical value is allowed.
/// The turn check judges the call's caller, in the repository at `top`:
/// markers, the caller's live actor and its ancestry refuse; a person's
/// terminal stays usable while an unrelated worker runs in the same
/// checkout.
fn check_authority_fields(
    call: &Call,
    top: &Path,
    actor: &str,
    before: &Value,
    after: &Value,
) -> Result<(), GraphError> {
    let agents = |value: &Value| {
        value
            .get("agents")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    if !agents(before)
        .into_iter()
        .chain(agents(after))
        .any(|name| authority_fields_changed(&before["agents"][&name], &after["agents"][&name]))
    {
        return Ok(());
    }
    let outside = || -> Result<(), String> {
        let common = mdkg_git::common_dir(top)
            .map_err(|_| "cannot identify the repository for the turn check".to_owned())?;
        let caller = call
            .caller()
            .ok_or_else(|| "cannot identify the caller".to_owned())?;
        let cwd = caller
            .cwd
            .as_ref()
            .ok_or_else(|| "cannot identify the caller's repository".to_owned())?;
        mdkg_session::approval::outside_turn_by_ancestry(
            &common,
            actor,
            &[top, cwd],
            caller.marked(),
            caller.pid,
        )
    };
    outside().map_err(|why| authority_field_refused(&why))
}

fn file_lease(
    repo: &Repo,
    store: &mut mdkg_coord_sqlite::Store,
    actor: &str,
    session: Option<&str>,
    scope: &mdkg_coord::Scope,
    now: u64,
) -> Result<(mdkg_coord::LeaseId, bool), GraphError> {
    use crate::leases::cap::claim_within_cap;
    use crate::leases::model::{covering_lease, refusal};
    use mdkg_coord::{Command, Mode, Outcome};
    let state = store.coordinator().map_err(store_error)?;
    // The actor's lease covering the path, reused and then committed:
    // refused when another session than the call's holds it, before
    // anything is written (LEASESESSION).
    let existing = covering_lease(&state, actor, scope);
    if let Some(l) = existing {
        crate::leases::engine::check_session(l, session)?;
    }
    let taken = existing.is_none();
    let lease = if let Some(lease) = existing {
        if &lease.scope != scope || lease.mode != Mode::Exclusive {
            return Err(GraphError::conflict(
                Code::CoordLeaseHeld,
                "a config change needs an exclusive lease on each changed file",
            )
            .with_hint("release the covering or shared lease, then retry"));
        }
        lease.id.clone()
    } else {
        let claim = Command::Claim {
            owner: actor.into(),
            scope: scope.clone(),
            mode: Mode::Exclusive,
            now,
            request: None,
            node: None,
            branch: None,
        };
        match claim_within_cap(repo, store, claim)? {
            Outcome::Lease { lease } => lease,
            Outcome::Refused { error } => return Err(refusal(&error)),
            _ => {
                return Err(GraphError::failure(
                    Code::CoordLeaseHeld,
                    "the config's lease wasn't granted",
                ));
            }
        }
    };
    Ok((lease, taken))
}

/// The change, made under an exclusive lease on the config: published on
/// the graph ref in ref mode, committed in checkout mode.
fn record(
    call: &Call,
    root: &Path,
    redirect: Option<&Redirect>,
    key: &str,
    change: &Change<'_>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<SetData>, GraphError> {
    use crate::leases::model::refusal;
    use crate::leases::repo::{check_scope_text, require_writable};
    use crate::record::publish::{Effects, Publish, RequestIds, Wrote, prepare_record_publish};
    use mdkg_coord::{Command, Outcome};

    if call.read_only() {
        return Err(GraphError::usage(
            Code::StoreReadOnly,
            "config set takes the config's lease, and the call is read-only; nothing was written",
        )
        .with_hint("run it on a call opened for writes"));
    }
    let native = matches!(change, Change::Compute(Computed { files: Some(_), .. }));
    let documents_only = matches!(change, Change::Compute(Computed { value: None, .. }));
    let clock = call.clock();
    let env = call.env();
    let now = clock.now_ms;
    let fault = |step: &str| call.fault(step);
    let now_fn = move || now;
    let mut fx = Effects {
        fault: &fault,
        notices: Vec::new(),
        lease_ttl_ms: clock.lease_ttl_ms,
        requests: RequestIds::default(),
        clock: &now_fn,
        session: env.session.clone(),
    };
    // Every store open, the replay's included, is under the call's own
    // store policy (its upgrade switch), never this process's.
    let opened = open_repo(call, root)?;
    if let Some(target) = redirect {
        projection::verify_opened_redirect(target, &opened.top)?;
    }
    let store_path = mdkg_coord_sqlite::git::store_path(&opened.top).map_err(git_error)?;
    let open_store = || -> Result<mdkg_coord_sqlite::Store, GraphError> {
        crate::store::unreachable_store(&store_path)?;
        call.open_store_at(&store_path)?.ok_or_else(|| {
            GraphError::usage(
                Code::StoreReadOnly,
                "config set writes the coordinator store, and the call is read-only",
            )
        })
    };
    // Ref mode: bound to the graph ref, with the cache brought to the tip
    // and any pending intent replayed, as every command binds it.
    let bound = crate::record::publish::bind(
        &opened.top,
        root,
        false,
        &crate::record::publish::writer_lock,
        Some(&open_store),
        &mut fx,
        native.then_some(&call.inputs),
    );
    notices.append(&mut fx.notices);
    let repo = match bound? {
        Some(mode) => Repo::from_ref_mode(mode, merge_driver(call)),
        None => opened,
    };
    let ref_mode = repo.mode.clone();
    if documents_only {
        crate::graph_repair::require_writable_for_context_render_top(
            &repo.top,
            ref_mode.is_some(),
        )?;
    } else {
        require_writable(&repo.top, ref_mode.is_some())?;
    }
    // In the shared graph checkout the change is committed under the graph
    // writer's lock, from before the config is read to the commit: the
    // CLI's dispatch already holds it, and this call takes it otherwise.
    let _writer = match ref_mode {
        None if documents_only => {
            crate::graph_repair::lock_writer_unless_held_for_context_render(&repo.top)?
        }
        None => mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
            .map_err(mdkg_session::RunError::into_graph_error)?,
        Some(_) => None,
    };
    crate::record::edits::refuse_linked_folders(&repo.root, CONFIG)?;
    let scope = repo.leaf(CONFIG)?;
    check_scope_text(&scope)?;
    let actor = match redirect {
        Some(target) => target.actor.clone(),
        None => repo.actor(call.actor().map(str::to_owned)),
    };
    crate::mail::check_actor_mailbox(&actor, true)?;
    // A human, role, turn or mdkg name is refused here, before anything
    // is written.
    crate::actor::check_actor(&actor)?;
    // Checkout mode: checked before any lease is taken.
    let checkout = match &ref_mode {
        Some(_) => None,
        None => {
            let authority = mdkg_session::orchestration::config_authority(&repo.root)
                .map_err(mdkg_session::RunError::into_graph_error)?;
            let (bytes, _) = checkout_bytes(&repo, &authority, native)?;
            Some((authority, bytes))
        }
    };
    let held = crate::leases::holds::require_authority_hold(
        &repo, &actor, &scope, None, clock, env, notices,
    )?;
    let mut store = repo.configure_store(open_store()?);
    notices.extend(crate::store::upgrade_notices(&store));
    repo.observe(&mut store, now)?;
    let (lease, taken) = file_lease(
        &repo,
        &mut store,
        &actor,
        env.session.as_deref(),
        &scope,
        now,
    )?;
    let release_id = |store: &mut mdkg_coord_sqlite::Store,
                      id: &mdkg_coord::LeaseId|
     -> Result<(), GraphError> {
        let outcome = store
            .execute(&Command::Release {
                owner: actor.clone(),
                lease: id.clone(),
                now,
            })
            .map_err(store_error)?;
        if let Outcome::Refused { error } = outcome {
            return Err(refusal(&error));
        }
        Ok(())
    };
    let release = |store: &mut mdkg_coord_sqlite::Store| -> Result<(), GraphError> {
        // `config-release` stands in for a release the store refuses.
        call.fault("config-release")?;
        release_id(store, &lease)
    };
    let commit_meta = || match change {
        Change::Set(_) => (format!("config set {key}"), Vec::new()),
        Change::Unset => (format!("config unset {key}"), Vec::new()),
        Change::Compute(computed) => match computed.meta {
            Some(build) => build(),
            None => (computed.message.clone(), computed.trailers.clone()),
        },
    };
    let files = |at: &At<'_>, after: &Value| match change {
        Change::Compute(Computed {
            files: Some(build), ..
        }) => build(at, &repo, after),
        _ => Ok(Vec::new()),
    };
    // A document-only publication preserves a caller's pre-existing leases and
    // authority holds, settling only temporary leases it acquired for committed
    // paths and releasing temporary leases on working-copy-only repairs.
    let config_committed = std::cell::Cell::new(false);
    let commit_leases = std::cell::RefCell::new(Vec::<(String, mdkg_coord::Scope)>::new());
    let extra_taken = std::cell::RefCell::new(Vec::<(mdkg_coord::LeaseId, bool)>::new());
    let extra_holds = std::cell::RefCell::new(Vec::new());
    let file_notices = std::cell::RefCell::new(Vec::new());
    let lease_files = |store: &mut mdkg_coord_sqlite::Store,
                       config_changed: bool,
                       edits: &[projection::Edit]|
     -> Result<(), GraphError> {
        if config_changed {
            commit_leases
                .borrow_mut()
                .push((lease.to_string(), scope.clone()));
        }
        for edit in edits {
            let leaf = repo.leaf(&edit.path)?;
            check_scope_text(&leaf)?;
            let held = crate::leases::holds::require_authority_hold(
                &repo,
                &actor,
                &leaf,
                None,
                clock,
                env,
                &mut file_notices.borrow_mut(),
            )?;
            let (id, took) = file_lease(&repo, store, &actor, env.session.as_deref(), &leaf, now)?;
            if edit.commit && (!documents_only || took) {
                commit_leases
                    .borrow_mut()
                    .push((id.to_string(), leaf.clone()));
                extra_holds.borrow_mut().push((leaf, held));
            }
            if took {
                extra_taken.borrow_mut().push((id, edit.commit));
            }
        }
        Ok(())
    };
    let result = (|| {
        let report = match &ref_mode {
            Some(mode) => {
                let graph = mode.graph.name.clone();
                let mut changesets = Vec::new();
                let mut base = String::new();
                let request = fx.requests.next_id();
                let wrote = prepare_record_publish(
                    mode,
                    &mut store,
                    (&request, "config", &actor),
                    |w, store| {
                        // The cache is at the tip, under the exclusive lock.
                        base = w.base().to_owned();
                        let at = At {
                            top: &repo.top,
                            commit: &base,
                            graph_root: repo.prefix.trim_end_matches('/'),
                        };
                        let applied =
                            apply(&at, &read_regular(&repo.root.join(CONFIG))?, key, change)?;
                        check_authority_fields(
                            call,
                            &repo.top,
                            &actor,
                            &applied.before,
                            &applied.after,
                        )?;
                        let config_changed = applied.changed();
                        config_committed.set(config_changed);
                        if config_changed {
                            w.write(scope.as_str(), &applied.bytes)?;
                        }
                        let edits = files(&at, &applied.after)?;
                        let graph_edits: Vec<_> = edits.into_iter().filter(|e| e.commit).collect();
                        lease_files(store, config_changed, &graph_edits)?;
                        let mut allowed = Vec::new();
                        if config_changed {
                            allowed.push(scope.clone());
                        }
                        for edit in graph_edits {
                            let leaf = repo.leaf(&edit.path)?;
                            allowed.push(leaf.clone());
                            match edit.new {
                                Some(bytes) => w.write(leaf.as_str(), &bytes)?,
                                None => w.delete(leaf.as_str())?,
                            }
                        }
                        call.fault("config-written")?;
                        let (message, mut trailers) = commit_meta();
                        if matches!(
                            change,
                            Change::Compute(Computed {
                                exact_parent: true,
                                ..
                            })
                        ) {
                            trailers.push(("Mdkg-Exact-Parent".to_owned(), "true".to_owned()));
                        }
                        Ok((
                            Publish {
                                message,
                                leases: commit_leases
                                    .borrow()
                                    .iter()
                                    .map(|(id, _)| id.clone())
                                    .collect(),
                                allowed,
                                trailers,
                            },
                            applied,
                        ))
                    },
                    |store, prepared| {
                        let source = mdkg_coord::Source {
                            commit: prepared.commit.clone(),
                            branch: graph.clone(),
                        };
                        changesets = crate::record::edits::record_changesets(
                            &repo,
                            store,
                            &actor,
                            &commit_leases.borrow(),
                            &[],
                            &source,
                            now,
                            None,
                            None,
                        )?;
                        Ok(())
                    },
                    &mut fx,
                );
                notices.append(&mut fx.notices);
                match wrote? {
                    Wrote::Done(applied, Some(written)) => {
                        if taken && !config_committed.get() {
                            release(&mut store)?;
                        }
                        data(
                            key,
                            applied,
                            base,
                            Some((written.receipt.commit, changesets)),
                            Some(graph),
                            scope.to_string(),
                            false,
                        )
                    }
                    Wrote::Done(applied, None) => {
                        // Only a lease this call took: one the actor held
                        // before stays theirs.
                        if taken {
                            release(&mut store)?;
                        }
                        for (id, _) in extra_taken.borrow_mut().drain(..) {
                            release_id(&mut store, &id)?;
                        }
                        data(
                            key,
                            applied,
                            base,
                            None,
                            Some(graph),
                            scope.to_string(),
                            false,
                        )
                    }
                    // Request ids are minted per call, so a replay of this
                    // one can't be found here.
                    Wrote::Already(_) => {
                        return Err(GraphError::failure(
                            Code::IoWriteFailed,
                            "this change's request was already published",
                        ));
                    }
                }
            }
            None => {
                let (authority, bytes) = checkout.expect("checkout mode read its config");
                let at = At {
                    top: &repo.top,
                    commit: &authority.commit,
                    graph_root: repo.prefix.trim_end_matches('/'),
                };
                let applied = apply(&at, &bytes, key, change)?;
                check_authority_fields(call, &repo.top, &actor, &applied.before, &applied.after)?;
                let path = repo.root.join(CONFIG);
                let all_edits = files(&at, &applied.after)?;
                let edits: Vec<_> = all_edits.iter().filter(|e| e.commit).cloned().collect();
                let config_changed = applied.changed();
                config_committed.set(config_changed);
                if !config_changed && all_edits.is_empty() {
                    if taken {
                        release(&mut store)?;
                    }
                    return Ok(Report::ok(data(
                        key,
                        applied,
                        authority.commit,
                        None,
                        None,
                        scope.to_string(),
                        false,
                    )));
                }
                if native {
                    let mut check_paths = Vec::new();
                    let mut owned_leaves = Vec::new();
                    for edit in &all_edits {
                        owned_leaves.push(repo.leaf(&edit.path)?);
                    }
                    if config_changed {
                        check_paths.push(scope.as_str());
                    }
                    for leaf in &owned_leaves {
                        check_paths.push(leaf.as_str());
                    }
                    projection::require_clean_index(&repo.top, &check_paths)?;
                }
                lease_files(&mut store, config_changed, &all_edits)?;
                if !config_changed && edits.is_empty() {
                    // Working-copy-only repair (`context render` restoring
                    // unstaged drift on generated scope docs whose committed
                    // blobs already match): runs under the graph writer lock,
                    // clean-index check, and coordinator leases, with no empty
                    // Git commit and no pre-held caller lease settled.
                    projection::Applied::write(&repo.root, &all_edits)?.keep();
                    if taken {
                        release(&mut store)?;
                    }
                    for (id, _) in extra_taken.borrow_mut().drain(..) {
                        release_id(&mut store, &id)?;
                    }
                    return Ok(Report::ok(data(
                        key,
                        applied,
                        authority.commit,
                        None,
                        None,
                        scope.to_string(),
                        false,
                    )));
                }
                // In the shared graph checkout, a crash from the write to
                // the commit would leave the config changed and freeze
                // every graph writer: the journal lets the next one put it
                // back. It goes when this command returns.
                let journal_cfg = config_changed.then_some((
                    path.as_path(),
                    bytes.as_slice(),
                    applied.bytes.as_slice(),
                ));
                let _journal = projection::journal(&repo, journal_cfg, &edits)?;
                let mut projected = projection::Applied::write(&repo.root, &all_edits)?;
                // `config-renamed` stands in for a failure after the
                // rename (syncing the folder), so the restore is tested.
                if config_changed {
                    let written = crate::record::edits::atomic_write(&path, &applied.bytes)
                        .map_err(|e| e.to_string())
                        .and_then(|()| {
                            call.fault("config-renamed")
                                .map_err(|e| e.diagnostic.message.clone())
                        });
                    if let Err(e) = written {
                        // The rename may have landed before a later step
                        // (syncing the folder) failed: put the committed bytes
                        // back whenever the file no longer holds them.
                        let error = format!("writing the config: {e}");
                        if read_regular(&path).ok().as_deref() != Some(bytes.as_slice())
                            && let Err(restore) = crate::record::edits::atomic_write(&path, &bytes)
                        {
                            return Err(GraphError::failure(
                                Code::IoWriteFailed,
                                format!("{error}; restoring the config failed: {restore}"),
                            ));
                        }
                        return Err(GraphError::failure(Code::IoWriteFailed, error));
                    }
                }
                let mut committed = false;
                let recorded = call.fault("config-written").and_then(|()| {
                    // `config-staged` stands in for a failure after git
                    // staged the file (its `diff --cached`, say), so the
                    // unstaging below is tested.
                    if let Err(e) = call.fault("config-staged") {
                        stage_for_test(&repo.top, scope.as_str(), false);
                        return Err(e);
                    }
                    // `config-staged-locked` also leaves the index locked,
                    // so the unstaging fails and the restore still runs.
                    if let Err(e) = call.fault("config-staged-locked") {
                        stage_for_test(&repo.top, scope.as_str(), true);
                        return Err(e);
                    }
                    let (message, trailers) = commit_meta();
                    let checkout_message = projection::format_checkout_message(&message, &trailers);
                    if native {
                        let leases_now = commit_leases.borrow();
                        let spec = projection::CommitSpec {
                            call,
                            repo: &repo,
                            actor: &actor,
                            base: &authority.commit,
                            message: &checkout_message,
                            leases: &leases_now,
                            edits: &edits,
                            config: config_changed.then_some(applied.bytes.as_slice()),
                        };
                        let (made, saved) = projection::commit(&spec, &mut store)?;
                        committed = true;
                        return saved.map(|changesets| (made, changesets));
                    }
                    crate::record::edits::commit_and_record(
                        &repo,
                        &mut store,
                        &actor,
                        &commit_leases.borrow(),
                        &[],
                        &checkout_message,
                        now,
                        None,
                        None,
                    )
                    .map(|r| (r.commit, r.changesets))
                    .map_err(|(error, done)| {
                        // A commit is never undone, even when the store
                        // couldn't record it.
                        committed = done;
                        error
                    })
                });
                // A commit that left HEAD where it was committed nothing
                // (git didn't stage the file): never reported as made.
                let recorded = recorded.and_then(|r| {
                    if r.0 == authority.commit {
                        // Nothing landed, so the working file is restored.
                        Err(GraphError::failure(
                            Code::IoWriteFailed,
                            "git committed nothing for the config change",
                        ))
                    } else {
                        Ok(r)
                    }
                });
                if recorded.is_ok() || committed {
                    projected.keep();
                }
                match recorded {
                    Ok(r) => {
                        if taken && !config_changed {
                            release(&mut store)?;
                        }
                        for (id, was_committed) in extra_taken.borrow_mut().drain(..) {
                            if !was_committed {
                                release_id(&mut store, &id)?;
                            }
                        }
                        data(
                            key,
                            applied,
                            authority.commit,
                            Some(r),
                            None,
                            scope.to_string(),
                            false,
                        )
                    }
                    Err(error) => {
                        // Nothing may stay staged to slip into a later
                        // commit: the index held HEAD's entry before (the
                        // checks above), so it is put back to HEAD's.
                        // Both are tried, and both failures reported.
                        if !committed && config_changed {
                            let mut failed = Vec::new();
                            if !native && let Err(unstage) = unstage(&repo.top, scope.as_str()) {
                                failed.push(format!("unstaging the config failed: {unstage}"));
                            }
                            if let Err(restore) = crate::record::edits::atomic_write(&path, &bytes)
                            {
                                failed.push(format!("restoring the config failed: {restore}"));
                            }
                            if !failed.is_empty() {
                                return Err(GraphError::failure(
                                    Code::IoWriteFailed,
                                    format!("{}; {}", error.diagnostic.message, failed.join("; ")),
                                ));
                            }
                        }
                        return Err(error);
                    }
                }
            }
        };
        // The authority's lease is released only when `.mdkg/config.json`
        // itself was committed: a no-op or doc-only commit leaves the actor
        // holding any pre-existing config authority hold.
        let released = if report.commit.is_some() && config_committed.get() {
            crate::record::done::release_at_authority(&repo, &actor, &scope, held.as_ref(), env)
        } else {
            None
        };
        let mut report = Report::ok(report);
        report.diagnostics.extend(released);
        if report.data.as_ref().is_some_and(|d| d.commit.is_some()) {
            for (leaf, hold) in extra_holds.borrow().iter() {
                report
                    .diagnostics
                    .extend(crate::record::done::release_at_authority(
                        &repo,
                        &actor,
                        leaf,
                        hold.as_ref(),
                        env,
                    ));
            }
        }
        Ok(report)
    })();
    notices.append(&mut file_notices.borrow_mut());
    match result {
        // A lease that couldn't be released may still be held: named by
        // its id, which `status` lists. No release command is suggested:
        // beside a lease authority, a release by path reaches the
        // authority's lease, not this clone's.
        Err(mut error) => {
            if taken && let Err(release) = release(&mut store) {
                error.diagnostic.message = format!(
                    "{}; releasing this command's lease {lease} on the config failed, so it \
                     may still be held in this clone's coordinator until it expires: {}",
                    error.diagnostic.message, release.diagnostic.message
                );
            }
            for (id, _) in extra_taken.borrow().iter() {
                let _ = release_id(&mut store, id);
            }
            Err(error)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// [`super::apply`] for a set or unset, which reads no graph root.
    fn apply(before: &[u8], key: &str, change: &Change<'_>) -> Result<Applied, GraphError> {
        let at = At {
            top: Path::new("."),
            commit: "",
            graph_root: "",
        };
        super::apply(&at, before, key, change)
    }

    #[test]
    fn a_hint_names_only_a_path_that_needs_no_quoting() {
        assert_eq!(shell_word(".mdkg/config.json"), ".mdkg/config.json");
        assert_eq!(
            shell_word("services/api/.mdkg/config.json"),
            "services/api/.mdkg/config.json"
        );
        for odd in [
            "pkg;touch x;#/.mdkg/config.json",
            "a b/.mdkg/config.json",
            "$(x)/c",
            "-x",
            "",
        ] {
            assert_eq!(shell_word(odd), "<path>", "{odd}");
        }
    }

    fn config() -> Vec<u8> {
        serde_json::to_vec_pretty(&json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": "0192f3a0-0000-7000-8000-000000000000",
            "coordination": {"messages": {"ack_grace_days": 7}}
        }))
        .unwrap()
    }

    #[test]
    fn a_crlf_checkout_of_an_lf_blob_is_the_same_text() {
        assert!(same_text(b"{\n}\n", b"{\r\n}\r\n"));
        assert!(same_text(b"{\n}\n", b"{\n}\n"));
        assert!(!same_text(b"{\n}\n", b"{\r\n }\r\n"));
        assert!(!same_text(b"{\r\n}\n", b"{\r\n}\r\n"));
        assert!(!same_text(b"{\n}\n", b"{\r}\n"));
        // Mixed endings aren't a whole-file conversion.
        assert!(!same_text(b"{\n}\n", b"{\r\n}\n"));
    }

    #[test]
    fn a_set_changes_one_key_and_keeps_the_rest() {
        let a = apply(
            &config(),
            "coordination.messages.ack_grace_days",
            &Change::Set("0"),
        )
        .unwrap();
        assert!(a.changed());
        assert_eq!(a.before.pointer(&a.at), Some(&json!(7)));
        assert_eq!(a.after.pointer(&a.at), Some(&json!(0)));
        assert_eq!(a.after["graph_id"], "0192f3a0-0000-7000-8000-000000000000");
        let d = diff(&a.before, &a.after);
        assert!(d.contains("-      \"ack_grace_days\": 7"), "{d}");
        assert!(d.contains("+      \"ack_grace_days\": 0"), "{d}");
        let p = apply(
            &config(),
            "/coordination/messages/ack_grace_days",
            &Change::Set("7"),
        )
        .unwrap();
        assert!(!p.changed(), "the same value changes nothing");
        assert!(diff(&p.before, &p.after).is_empty());
    }

    /// P2CAP: the review round cap is a known setting, set like any other
    /// and checked by the rule that reads it ([`crate::mail::round_cap`]).
    #[test]
    fn the_review_round_cap_is_a_known_setting() {
        let a = apply(
            &config(),
            "coordination.reviews.round_cap",
            &Change::Set("3"),
        )
        .unwrap_or_else(|e| panic!("{:?}", e.diagnostic));
        assert!(a.changed());
        assert_eq!(a.after.pointer(&a.at), Some(&json!(3)));
        assert_eq!(crate::mail::round_cap(&a.after).expect("cap"), 3);
        assert_eq!(crate::mail::round_cap(&a.before).expect("cap"), 2);
    }

    /// P2PARAMS: the close gate's blocking severity and the per-actor
    /// lease cap are known settings, set like any other and read by the
    /// rules that use them; with none set, each reads today's value.
    #[test]
    fn the_close_and_lease_parameters_are_known_settings() {
        let a = apply(
            &config(),
            "coordination.close.blocking_severity",
            &Change::Set("minor"),
        )
        .unwrap_or_else(|e| panic!("{:?}", e.diagnostic));
        assert!(a.changed());
        let read = crate::entries::gate::blocking_severity;
        assert_eq!(read(&a.after).expect("severity"), "minor");
        assert_eq!(read(&a.before).expect("severity"), "major");
        let a = apply(
            &config(),
            "coordination.leases.max_per_actor",
            &Change::Set("8"),
        )
        .unwrap_or_else(|e| panic!("{:?}", e.diagnostic));
        assert!(a.changed());
        assert_eq!(a.after.pointer(&a.at), Some(&json!(8)));
    }

    #[test]
    fn out_of_range_unknown_and_identity_keys_are_refused() {
        for (key, value) in [
            ("coordination.messages.ack_grace_days", "3651"),
            ("coordination.messages.ack_grace_days", "-1"),
            ("coordination.messages.human_hold_days", "0"),
            ("coordination.messages.retention", "\"forever\""),
            ("coordination.leases.default", "\"advisory\""),
            ("coordination.mesages.ack_grace_days", "1"),
            ("coordination.messages.ack_grace", "1"),
            ("nonsense", "1"),
            ("graph_id", "\"0192f3a0-0000-7000-8000-000000000001\""),
            ("coordination.messages", "{\"ack_grace\": 1}"),
            ("coordination.messages.ack_grace_days", "{"),
            ("coordination.reviews.round_cap", "0"),
            ("coordination.reviews.round_cap", "101"),
            ("coordination.reviews.round_cap", "\"two\""),
            ("coordination.reviews.round_caps", "2"),
            ("coordination.close.blocking_severity", "\"critical\""),
            ("coordination.close.blocking_severity", "\"blocker\""),
            ("coordination.close.blocking_severity", "3"),
            ("coordination.close.blocking", "\"major\""),
            ("coordination.leases.max_per_actor", "0"),
            ("coordination.leases.max_per_actor", "1001"),
            ("coordination.leases.max_per_actor", "\"8\""),
        ] {
            let e = apply(&config(), key, &Change::Set(value))
                .err()
                .unwrap_or_else(|| panic!("{key} = {value} must be refused"));
            assert!(
                matches!(e.diagnostic.code, Code::ConfigInvalid | Code::UsageBadValue),
                "{key} = {value}: {:?}",
                e.diagnostic
            );
        }
    }

    #[test]
    fn telemetry_is_a_known_section_checked_at_set_time() {
        for (key, value) in [
            ("telemetry.otlp_file", "\"telemetry/turns.jsonl\""),
            ("telemetry.otlp_rotate_days", "3"),
            (
                "telemetry",
                "{\"otlp_file\": \"t.jsonl\", \"otlp_rotate_bytes\": 1024}",
            ),
        ] {
            let p = apply(&config(), key, &Change::Set(value))
                .unwrap_or_else(|e| panic!("{key} = {value}: {:?}", e.diagnostic));
            assert!(p.changed(), "{key}");
        }
        for (key, value) in [
            ("telemetry.otlp_file", "\"\""),
            ("telemetry.otlp_file", "7"),
            (
                "telemetry",
                "{\"otlp_file\": \"t.jsonl\", \"otlp_rotate_days\": 0}",
            ),
            ("telemetry", "[]"),
            ("telemetry.otlp_file", "\"/tmp/turns.jsonl\""),
        ] {
            let e = apply(&config(), key, &Change::Set(value))
                .err()
                .unwrap_or_else(|| panic!("{key} = {value} must be refused"));
            assert_eq!(e.diagnostic.code, Code::ConfigInvalid, "{key} = {value}");
        }
    }

    #[test]
    fn an_agent_policy_the_supervisor_would_refuse_is_refused_at_set_time() {
        for (key, value) in [
            ("agents.defaults.env.inherit", "\"sometimes\""),
            ("agents.defaults.env", "{\"inherit\": true, \"extra\": 1}"),
            ("agents.worker.policy.env.inherit", "\"yes\""),
            ("agents", "{\"defaults\": {\"env\": {\"inherit\": 2}}}"),
        ] {
            let e = apply(&config(), key, &Change::Set(value))
                .err()
                .unwrap_or_else(|| panic!("{key} = {value} must be refused"));
            assert_eq!(e.diagnostic.code, Code::ConfigInvalid, "{key}");
            assert!(
                e.diagnostic.message.contains("env"),
                "{key}: {}",
                e.diagnostic.message
            );
        }
        let ok = apply(
            &config(),
            "agents.defaults.env.inherit",
            &Change::Set("true"),
        )
        .unwrap();
        assert!(ok.changed());
    }

    /// The one case `config set` no longer refuses (C11, G5 option b): an
    /// `env.allow` name of the right shape that only a launcher refuses
    /// (a provider key, a variable only the launcher sets). The kernel
    /// checks the policy's shape; `agents up` refuses the name when it
    /// reads the policy (mdkg-run's policy tests).
    #[test]
    fn an_env_allow_name_only_the_launcher_refuses_is_left_to_agents_up() {
        for name in ["ANTHROPIC_API_KEY", mdkg_git::TRUSTED_WORKTREE_ENV] {
            let value = format!("[\"{name}\"]");
            let a = apply(&config(), "agents.defaults.env.allow", &Change::Set(&value))
                .unwrap_or_else(|e| panic!("{name}: {}", e.diagnostic.message));
            assert!(a.changed(), "{name}");
        }
        // A malformed entry is still the kernel's to refuse.
        let e = apply(
            &config(),
            "agents.defaults.env.allow",
            &Change::Set("[\"A=B\"]"),
        )
        .err()
        .expect("a value, not a name, is refused");
        assert_eq!(e.diagnostic.code, Code::ConfigInvalid);
        assert!(e.diagnostic.message.contains("env.allow"));
    }

    #[test]
    fn the_work_location_is_refused_by_key_and_by_a_whole_work_change() {
        let local = serde_json::to_vec(&json!({
            "schema_version": 3, "format_version": "0.7",
            "graph_id": "0192f3a0-0000-7000-8000-000000000000",
            "work": {"location": "local", "other": 1}
        }))
        .unwrap();
        for key in ["work.location", "work.committed"] {
            for change in [
                Change::Set("\"git\""),
                Change::Set("\"local\""),
                Change::Unset,
            ] {
                let e = apply(&local, key, &change).err().expect("refused");
                assert!(e.diagnostic.message.contains("work.location"), "{key}");
                let hint = e.diagnostic.hint.as_deref().unwrap();
                assert!(hint.contains("work localize"), "{hint}");
                assert!(hint.contains("back into git") && hint.contains("graph ref"));
            }
        }
        assert!(apply(&local, "work", &Change::Unset).is_err());
        assert!(apply(&local, "work", &Change::Set("{\"location\": \"git\"}")).is_err());
        assert!(apply(&config(), "work", &Change::Set("{\"committed\": \"none\"}")).is_err());
        // A whole `work` set that keeps the location goes through.
        let kept = apply(&local, "work", &Change::Set("{\"location\": \"local\"}")).unwrap();
        assert!(kept.changed());
    }

    #[test]
    fn unset_removes_the_key_and_an_absent_key_changes_nothing() {
        let a = apply(
            &config(),
            "coordination.messages.ack_grace_days",
            &Change::Unset,
        )
        .unwrap();
        assert!(a.changed());
        assert_eq!(a.before.pointer(&a.at), Some(&json!(7)));
        assert_eq!(a.after.pointer(&a.at), None);
        assert_eq!(a.after["coordination"]["messages"], json!({}));
        let b = apply(
            &config(),
            "coordination.messages.human_hold_days",
            &Change::Unset,
        )
        .unwrap();
        assert!(!b.changed());
        assert!(apply(&config(), "coordination.bogus", &Change::Unset).is_err());
        assert!(apply(&config(), "graph_id", &Change::Unset).is_err());
    }

    #[test]
    fn diff_and_values_hide_credentials() {
        let a = apply(
            &config(),
            "customization.api_token",
            &Change::Set(concat!("\"sk-", "live-", "abcdefghijklmnopqrstuvwxyz\"")),
        )
        .expect("an open section takes the key");
        let d = diff(&a.before, &a.after);
        assert!(d.contains("+    \"api_token\""), "{d}");
        assert!(!d.contains("abcdefghijklmnop"), "{d}");
        let shown = shown_value(&a.after, &a.at).unwrap();
        assert!(!shown.to_string().contains("abcdefghijklmnop"), "{shown}");
    }

    /// A plain value is hidden for its key's name, or a parent's, as
    /// `config show` hides it, in both `old` and `new`.
    #[test]
    fn values_hidden_by_their_key_name_stay_hidden() {
        let mut before: Value = serde_json::from_slice(&config()).unwrap();
        before["customization"] = json!({"password": "plain words", "secrets": {"x": "plain"}});
        let before = serde_json::to_vec(&before).unwrap();
        for key in ["customization.password", "customization.secrets.x"] {
            let a = apply(&before, key, &Change::Unset).unwrap();
            assert_eq!(
                shown_value(&a.before, &a.at),
                Some(json!("[redacted]")),
                "{key}"
            );
            assert_eq!(shown_value(&a.after, &a.at), None, "{key}");
            assert!(!diff(&a.before, &a.after).contains("plain"), "{key}");
            let b = apply(&before, key, &Change::Set("\"other words\"")).unwrap();
            assert_eq!(
                shown_value(&b.after, &b.at),
                Some(json!("[redacted]")),
                "{key}"
            );
        }
    }

    /// A bad `agents.defaults` and a bad `agents.x` don't block each
    /// other's fix; a change that breaks a good policy is still refused.
    #[test]
    fn only_a_policy_the_change_breaks_is_refused() {
        let parts = |k: &str| k.split('.').map(str::to_owned).collect::<Vec<_>>();
        let bad = json!({"agents": {
            "defaults": {"env": {"inherit": "sometimes"}},
            "x": {"policy": {"env": {"inherit": "yes"}}}
        }});
        let mut fix_x = bad.clone();
        fix_x["agents"]["x"]["policy"]["env"]["inherit"] = json!(true);
        assert!(check_agents(&parts("agents.x"), &bad, &fix_x).is_ok());
        let mut fix_defaults = bad.clone();
        fix_defaults["agents"]["defaults"]["env"]["inherit"] = json!(false);
        assert!(check_agents(&parts("agents.defaults"), &bad, &fix_defaults).is_ok());
        let mut unset_x = bad.clone();
        unset_x["agents"].as_object_mut().unwrap().remove("x");
        assert!(check_agents(&parts("agents.x"), &bad, &unset_x).is_ok());

        let good = json!({"agents": {"x": {"policy": {"env": {"inherit": true}}}}});
        let mut break_x = good.clone();
        break_x["agents"]["x"]["policy"]["env"]["inherit"] = json!("yes");
        assert!(check_agents(&parts("agents.x"), &good, &break_x).is_err());
        let mut break_defaults = good.clone();
        break_defaults["agents"]["defaults"] = json!({"env": {"inherit": "sometimes"}});
        assert!(check_agents(&parts("agents.defaults"), &good, &break_defaults).is_err());
    }

    /// G5's one exception (C11, option b), seen from the rule above: a
    /// launcher-only `env.allow` name is a value `config set` no longer
    /// judges, so a policy holding one isn't already broken for it, and a
    /// change that breaks that policy's shape is refused. Before C11 the
    /// launcher's refusal of the old policy let such a change through.
    #[test]
    fn a_launcher_only_name_doesnt_make_a_policy_already_broken() {
        let parts = |k: &str| k.split('.').map(str::to_owned).collect::<Vec<_>>();
        let before = json!({"agents": {
            "defaults": {"env": {"allow": ["ANTHROPIC_API_KEY"]}},
            "x": {"policy": {"env": {"allow": [mdkg_git::TRUSTED_WORKTREE_ENV]}}}
        }});
        let mut after = before.clone();
        after["agents"]["defaults"]["env"]["inherit"] = json!("sometimes");
        let e = check_agents(&parts("agents.defaults.env.inherit"), &before, &after)
            .expect_err("the change breaks the shape");
        assert_eq!(e.diagnostic.code, Code::ConfigInvalid);
        assert!(
            e.diagnostic.message.contains("env.inherit"),
            "{}",
            e.diagnostic.message
        );
        let mut after = before.clone();
        after["agents"]["x"]["policy"]["env"]["inherit"] = json!("yes");
        assert!(check_agents(&parts("agents.x.policy.env.inherit"), &before, &after).is_err());
    }

    /// Respelling the legacy alias as the location it names isn't a move;
    /// changing the storage is.
    #[test]
    fn the_work_guard_compares_the_storage_selected() {
        let legacy = json!({"work": {"committed": "definitions"}});
        assert_eq!(
            work_location(&legacy),
            work_location(&json!({"work": {"location": "git"}}))
        );
        assert_eq!(
            work_location(&json!({"work": {"committed": "none"}})),
            work_location(&json!({"work": {"location": "local"}}))
        );
        assert_ne!(
            work_location(&legacy),
            work_location(&json!({"work": {"location": "local"}}))
        );
        assert_ne!(work_location(&legacy), work_location(&json!({})));
    }

    /// Through `apply`: a whole `work` set that respells the legacy alias
    /// goes through, one that changes the storage is refused.
    #[test]
    fn a_whole_work_set_may_respell_the_alias_but_not_move_the_work() {
        let mut legacy: Value = serde_json::from_slice(&config()).unwrap();
        legacy["work"] = json!({"committed": "definitions"});
        let legacy = serde_json::to_vec_pretty(&legacy).unwrap();
        let applied = apply(&legacy, "work", &Change::Set(r#"{"location":"git"}"#))
            .unwrap_or_else(|e| panic!("{}", e.diagnostic.message));
        assert!(applied.changed());
        assert_eq!(applied.after["work"], json!({"location": "git"}));
        for change in [Change::Set(r#"{"location":"local"}"#), Change::Unset] {
            let e = apply(&legacy, "work", &change).err().expect("refused");
            assert!(
                e.diagnostic.message.contains("work.location"),
                "{}",
                e.diagnostic.message
            );
        }
    }

    /// A key that looks like a credential is renamed in the diff and in
    /// `old`/`new`, as `config show` renames it, and the value under it is
    /// still found and hidden.
    #[test]
    fn a_key_that_looks_like_a_credential_is_renamed_in_the_diff_and_values() {
        let key = concat!("https://someone:SYNTHETIC_KEY_PASS", "@example.test/x");
        let before = json!({"mirrors": {}});
        let after = json!({"mirrors": {key: {"note": "plain"}}});
        let text = diff(&before, &after);
        assert!(!text.contains("SYNTHETIC_"), "{text}");
        assert!(text.contains("[redacted key 1]"), "{text}");
        let at = format!("/mirrors/{}", key.replace('~', "~0").replace('/', "~1"));
        assert_eq!(
            shown_value(&after, &at),
            Some(json!({"note": "[redacted]"}))
        );
        assert_eq!(
            shown_value(&after, &format!("{at}/note")),
            Some(json!("[redacted]"))
        );
    }

    #[test]
    fn checkout_message_formats_single_line_and_trailer_block() {
        assert_eq!(
            projection::format_checkout_message("context pin a", &[]),
            "context pin a"
        );
        assert_eq!(
            projection::format_checkout_message(
                "context pin a",
                &[("Ruling".to_owned(), "Keep it.".to_owned())]
            ),
            "context pin a\n\nRuling: Keep it."
        );
        assert_eq!(
            projection::format_checkout_message(
                "context pin a",
                &[
                    ("Ruling".to_owned(), "Keep it.".to_owned()),
                    ("Mdkg-Note".to_owned(), "Extra".to_owned()),
                ]
            ),
            "context pin a\n\nRuling: Keep it.\nMdkg-Note: Extra"
        );
    }

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn computed_meta_callback_supplies_locked_subject_and_ruling_trailer_in_ref_mode() {
        use std::cell::RefCell;
        use std::process::Command;

        let base = std::fs::canonicalize(std::env::temp_dir())
            .expect("tmp")
            .join(format!("mdkg-set-meta-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&base).expect("mkdir");
        let _tmp = TempDir(base.clone());
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir");
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Meta Test"]);
        git(&["config", "user.email", "meta@example.invalid"]);
        std::fs::write(repo.join("README.md"), "hi\n").expect("readme");
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "code"]);

        let graph_ref = "refs/heads/mdkg-workspace";
        git(&["config", "mdkg.graph.ref", graph_ref]);
        let kernel = crate::Kernel::new(crate::Options::default());
        let caller = crate::Caller {
            actor: Some("lead".to_owned()),
            cwd: Some(repo.clone()),
            ..crate::Caller::this_process()
        };
        let init_call = kernel
            .at(&repo, crate::OpenOptions::default())
            .expect("at")
            .call_as(caller.clone(), None)
            .expect("call");
        let init_report = init_call.run(
            "graph.init",
            &crate::Request {
                op: "graph.init",
                body: json!({ "work": "shared" }),
            },
        );
        assert_eq!(init_report.failure, None, "{:?}", init_report.diagnostics);

        // Start meta_cell with unlocked preview metadata (no Ruling trailer);
        // under the writer lock, `value` updates it to reflect a newly pruned
        // human ruling pin and its Ruling trailer.
        let meta_cell = RefCell::new((
            "context prune: preview-only (expired)".to_owned(),
            Vec::<(String, String)>::new(),
        ));
        let value = |_at: &At<'_>, _cfg: &Value| {
            *meta_cell.borrow_mut() = (
                "context prune: preview-only (expired), dec-human (expired)".to_owned(),
                vec![("Ruling".to_owned(), "Locked tip human ruling.".to_owned())],
            );
            Ok(json!({ "session": { "max_bytes": 4096, "pins": [] } }))
        };
        let commit_meta = || meta_cell.borrow().clone();
        let computed = Computed {
            message: String::new(),
            trailers: Vec::new(),
            meta: Some(&commit_meta),
            exact_parent: true,
            value: Some(&value),
            files: None,
        };
        let call = kernel
            .at(&repo, crate::OpenOptions::default())
            .expect("at")
            .call_as(caller, None)
            .expect("call");
        let report = run(&call, "context", &Change::Compute(&computed), false);
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let data = report.data.expect("set data");
        let commit = data.commit.expect("published commit");

        let subject = git(&["log", "-1", "--format=%s", &commit]);
        assert!(
            subject.contains("context prune: preview-only (expired), dec-human (expired)"),
            "expected locked subject, got: {subject}"
        );
        let ruling = git(&[
            "log",
            "-1",
            "--format=%(trailers:key=Ruling,valueonly,unfold)",
            &commit,
        ]);
        assert_eq!(ruling, "Locked tip human ruling.");
    }

    #[test]
    fn run_at_refuses_same_path_repo_replacement_before_opening_store() {
        use std::process::Command;

        let root = std::fs::canonicalize(std::env::temp_dir())
            .expect("tmp")
            .join(format!("mdkg-set-redir-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&root).expect("mkdir");
        let _tmp = TempDir(root.clone());
        let repo_a = root.join("repo-a");
        let init_repo = |dir: &Path| {
            std::fs::create_dir_all(dir).expect("mkdir");
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.name", "Test"],
                &["config", "user.email", "t@example.invalid"],
            ] {
                let out = Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(args)
                    .output()
                    .expect("git");
                assert!(out.status.success());
            }
            std::fs::write(dir.join("README.md"), "x\n").expect("readme");
            for args in [&["add", "README.md"][..], &["commit", "-q", "-m", "init"]] {
                let out = Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(args)
                    .output()
                    .expect("git");
                assert!(out.status.success());
            }
        };
        init_repo(&repo_a);
        let wt_graph = repo_a.join(".worktrees/graph");
        let add_wt = |dir: &Path| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "mdkg-sync",
                    wt_graph.to_str().expect("utf-8"),
                ])
                .output()
                .expect("git");
            assert!(out.status.success());
        };
        add_wt(&repo_a);
        let common_a = repo_a.join(".git");
        let git_dir_graph = common_a.join("worktrees/graph");

        // Capture Redirect at planning time with (dev, ino) DirIds.
        let planned_redirect = Redirect {
            root: wt_graph.clone(),
            root_id: DirId::of_plain_dir(&wt_graph).expect("root_id"),
            common_dir: common_a.clone(),
            common_id: DirId::of_plain_dir(&common_a).expect("common_id"),
            git_dir: git_dir_graph.clone(),
            git_dir_id: DirId::of_plain_dir(&git_dir_graph).expect("git_dir_id"),
            admin: "graph".to_owned(),
            actor: "repo-a".to_owned(),
        };

        // Replace repo_a at the EXACT SAME PATHNAME with a brand-new repository + worktree!
        let moved_a = root.join("repo-a-moved");
        std::fs::rename(&repo_a, &moved_a).expect("move repo-a");
        init_repo(&repo_a);
        add_wt(&repo_a);

        let kernel = crate::Kernel::new(crate::Options::default());
        let caller = crate::Caller {
            actor: Some("repo-a".to_owned()),
            cwd: Some(repo_a.clone()),
            ..crate::Caller::this_process()
        };
        let call = kernel
            .at(&repo_a, crate::OpenOptions::default())
            .expect("at")
            .call_as(caller, None)
            .expect("call");
        let computed = Computed {
            message: "Render scoped session context".to_owned(),
            trailers: Vec::new(),
            meta: None,
            exact_parent: false,
            value: None,
            files: None,
        };
        let report = run_at(
            &call,
            Some(&planned_redirect),
            "context",
            &Change::Compute(&computed),
            false,
        );
        assert!(
            report.failure.is_some(),
            "same-path replacement redirect must fail"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == Code::GraphIdentityMismatch),
            "{:?}",
            report.diagnostics
        );
        assert!(
            !repo_a.join(".git/mdkg/coord.sqlite").exists(),
            "replacement repo must never get a coordinator store created"
        );
    }
}
