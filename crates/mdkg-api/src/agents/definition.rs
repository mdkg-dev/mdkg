//! Agent definitions (`agents.add`, `agents.edit`, `agents.rm`): the
//! committed `.mdkg/agents/<name>.json` records, written under an
//! exclusive lease on the file, then committed in checkout mode or
//! published on the graph ref in ref mode (edd-01a18867 row 25).
//!
//! A definition splits by owner (KERNELFIRST P2AGENTDEF), with no change
//! to its file, which stays one `mdkg.agent.v1` object:
//! - the kernel's [`Record`]: who the agent is (the file's name), its
//!   `role` and whom it `reports_to`, which the coordinator class reads;
//! - the launcher-owned section: every other field (harness, model,
//!   effort, sandbox, approvals, policy and the rest). The kernel keeps it
//!   as given and never reads it; the host's launcher checks it
//!   ([`crate::Options::launcher_definition`]) before anything is written.
//!
//! The public surface: [`Definition::split`] (the record's checks),
//! [`LauncherCheck`] (what a host passes), [`path`] and [`directory`] (the
//! file's place), [`UNSETTABLE`], and the three handlers with their
//! requests and [`DefinitionData`]. Every interface reaches the handlers
//! through the registry; nothing else writes a definition.

use std::fs;
use std::path::{Path, PathBuf};

use mdkg_coord::{Command, Mode, Outcome};
use mdkg_coord_sqlite::Store;
use mdkg_format::Code;
use mdkg_format::Diagnostic;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;
use mdkg_session::orchestration::agent;
use mdkg_session::{Role, RunError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{bad_agent, run_error};
use crate::leases::inputs::Inputs;
use crate::leases::repo::Repo;
use crate::store::{git_error, store_error};
use crate::{Call, GraphRef as _, Report};

/// The launcher's check of a definition ([`crate::Options`]): given the
/// agent's name and the whole definition, it refuses one its launcher
/// can't run, and gives back the definition as the launcher writes it.
pub type LauncherCheck = fn(&str, Value) -> Result<Value, GraphError>;

/// The launcher's read of one committed definition ([`crate::Options`]):
/// given the agent's name, its committed value and whether that's a legacy
/// inline `agents.<name>` entry of the config (with no schema of its own)
/// rather than a definition file, it refuses one its launcher can't run,
/// and gives back the goal node the definition names, if any. The kernel
/// types no launcher field itself.
pub type LauncherRead = fn(&str, &Value, bool) -> Result<Option<String>, GraphError>;

/// A [`LauncherRead`]'s refusal of agent `name`'s definition as a kernel
/// reader reports it: its kind, code and path, never the launcher's
/// message, which can quote a value from the definition.
pub fn launcher_refused(name: &str, mut err: GraphError) -> GraphError {
    let code = err.diagnostic.code;
    let mut d = Diagnostic::error(
        code,
        format!(
            "agents.{name}: the launcher can't read its definition ({})",
            code.as_str()
        ),
    );
    d.path = err.diagnostic.path.take();
    d.hint = Some(format!("`{BIN} agents list` and `{BIN} doctor` say why"));
    GraphError::new(err.kind, d)
}

/// A committed config holding agents as the kernel reads it: an object
/// whose `agents`, if set, is an object (`null` is none).
pub fn check_agents_shape(config: &Value) -> Result<(), GraphError> {
    let refused = |what: &str| GraphError::usage(Code::UsageInvalidArguments, what.to_string());
    let object = config
        .as_object()
        .ok_or_else(|| refused("the committed agent configuration must be an object"))?;
    match object.get("agents") {
        None | Some(Value::Null | Value::Object(_)) => Ok(()),
        Some(_) => Err(refused("the committed config's agents must be an object")),
    }
}

/// The fields `agents edit --unset` may remove.
pub const UNSETTABLE: &[&str] = &[
    "extends",
    "cwd",
    "worktree",
    "model",
    "effort",
    "base",
    "instructions",
    "policy",
    "allow",
    "protect",
    "reports_to",
    "goal",
    "wake_kinds",
    "mode",
    "sandbox",
    "approvals",
    "follow",
];

/// The largest definition file.
const CAP: usize = 1 << 20;

/// The fields the kernel's [`Record`] holds; every other is the launcher's.
const RECORD_FIELDS: [&str; 3] = ["schema", "role", "reports_to"];

fn reports_to_default() -> String {
    "orchestrator".into()
}

/// The kernel's part of an agent definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// `mdkg.agent.v1`.
    pub schema: String,
    /// What the agent's sessions may do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    /// The actor receiving the agent's turn receipts and faults.
    #[serde(default = "reports_to_default")]
    pub reports_to: String,
}

/// An agent definition, split by owner.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    /// The kernel's record.
    pub record: Record,
    /// The launcher-owned section, as written: the kernel never reads it.
    pub launcher: Map<String, Value>,
}

impl Definition {
    /// `value` as agent `name`'s definition, its record checked as the
    /// kernel checks it: the name, the schema, the role and `reports_to`.
    pub fn split(name: &str, value: &Value) -> Result<Self, GraphError> {
        agent::check_name(name).map_err(run_error)?;
        let object = value
            .as_object()
            .ok_or_else(|| bad_agent(name, "must be an object"))?;
        let (mut kernel, mut launcher) = (Map::new(), Map::new());
        for (key, field) in object {
            if RECORD_FIELDS.contains(&key.as_str()) {
                kernel.insert(key.clone(), field.clone());
            } else {
                launcher.insert(key.clone(), field.clone());
            }
        }
        // Each field is read on its own, so a refusal names the agent and
        // the field and never echoes the value given: a credential put in
        // one by mistake must not reach the reader's output.
        let schema = match kernel.get("schema") {
            Some(Value::String(schema)) if schema == agent::SCHEMA => schema.clone(),
            _ => return Err(bad_agent(name, format!("schema must be {}", agent::SCHEMA))),
        };
        let role = match kernel.get("role") {
            None | Some(Value::Null) => None,
            Some(role) => Some(
                serde_json::from_value::<Role>(role.clone())
                    .map_err(|_| bad_agent(name, "role isn't a known role"))?,
            ),
        };
        let reports_to = match kernel.get("reports_to") {
            None => reports_to_default(),
            Some(Value::String(to)) => to.clone(),
            Some(_) => return Err(bad_agent(name, "reports_to must name an actor")),
        };
        mdkg_session::state::check_reports_to(name, &reports_to).map_err(run_error)?;
        let record = Record {
            schema,
            role,
            reports_to,
        };
        Ok(Self { record, launcher })
    }

    /// A legacy inline `agents.<name>` entry of the committed config,
    /// split as the definition it stands for: it predates the schema
    /// field, so one it doesn't give is implied, and a `null` `reports_to`
    /// is one it doesn't give, as the config's layers read it.
    pub fn split_inline(name: &str, entry: &Value) -> Result<Self, GraphError> {
        let mut value = entry.clone();
        if let Some(object) = value.as_object_mut() {
            object
                .entry("schema")
                .or_insert_with(|| Value::String(agent::SCHEMA.into()));
            if object.get("reports_to").is_some_and(Value::is_null) {
                object.remove("reports_to");
            }
        }
        Self::split(name, &value)
    }
}

/// Committed agents' [`Record`]s, by name.
pub type Records = std::collections::BTreeMap<String, Record>;

/// Each committed agent's [`Record`] in `authority`: its definition files
/// and the legacy inline entries no file replaces. Only the records and
/// the config's shape ([`check_agents_shape`]) are checked; the
/// launcher's sections are the host's.
pub fn records(authority: &mdkg_graph::graphref::Authority) -> Result<Records, GraphError> {
    check_agents_shape(&authority.config)?;
    authority
        .definitions
        .iter()
        .map(|(name, def)| {
            let split = if def.inline {
                Definition::split_inline(name, &def.value)
            } else {
                Definition::split(name, &def.value)
            }?;
            Ok((name.clone(), split.record))
        })
        .collect()
}

/// The graph authority at `root`, pinned once, with its agents'
/// [`records`]: the selected graph's committed definitions, never a user
/// or local layer.
pub fn committed_records(
    root: &Path,
) -> Result<(mdkg_graph::graphref::Authority, Records), GraphError> {
    let authority = mdkg_session::orchestration::authority(root).map_err(run_error)?;
    let records = records(&authority)?;
    Ok((authority, records))
}

/// `agents add` and `agents edit`'s request: the CLI's flags.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DefineRequest {
    /// The actor name and definition filename, without `.json`.
    pub agent: String,
    /// A complete definition to start from, before the other fields apply;
    /// relative to the caller's folder.
    pub file: Option<PathBuf>,
    pub harness: Option<String>,
    pub role: Option<String>,
    pub cwd: Option<PathBuf>,
    /// Give a worker its own worktree.
    #[serde(default)]
    pub worktree: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub base: Option<String>,
    pub instructions: Option<String>,
    /// The per-agent turn policy, as a JSON object's text.
    pub policy: Option<String>,
    /// The mail delivery shape: `policy.shape`.
    pub delivery: Option<String>,
    pub reports_to: Option<String>,
    pub goal: Option<String>,
    /// Mail kinds that start a turn; empty disables mail-triggered wakes.
    pub wake_kinds: Option<Vec<String>>,
    pub extends: Option<String>,
    pub mode: Option<String>,
    pub sandbox: Option<String>,
    pub approvals: Option<String>,
    /// Fields to remove ([`UNSETTABLE`]).
    #[serde(default)]
    pub unset: Vec<String>,
}

/// `agents rm`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveRequest {
    /// The agent whose definition file goes.
    pub agent: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DefinitionData {
    pub agent: String,
    pub path: PathBuf,
    /// The commit holding the definition change (current HEAD for a no-op).
    pub commit: String,
    pub changesets: Vec<String>,
    // The definition as written, record and section together; its schema
    // is the file's, `mdkg.agent.v1`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<mdkg_session::orchestration::agent::Definition>")]
    pub definition: Option<Value>,
}

/// What a definition command does to the definition file.
enum Change {
    /// Write it (`replace`: it exists and is replaced in place).
    Write {
        definition: Value,
        replace: bool,
    },
    Remove,
}

/// The `agents.add` operation: a new definition, from `--file` and the
/// fields given.
pub(crate) fn add(call: &Call, req: &DefineRequest) -> Report<DefinitionData> {
    reported(call, |inputs, notices| {
        record(call, inputs, &req.agent, "Add", notices, |repo, path| {
            proposed(call, repo, path, req, false)
        })
    })
}

/// The `agents.edit` operation: the fields given change; the others stay.
pub(crate) fn edit(call: &Call, req: &DefineRequest) -> Report<DefinitionData> {
    reported(call, |inputs, notices| {
        record(call, inputs, &req.agent, "Edit", notices, |repo, path| {
            proposed(call, repo, path, req, true)
        })
    })
}

/// The `agents.rm` operation: the definition file goes; local sessions
/// and history stay.
pub(crate) fn rm(call: &Call, req: &RemoveRequest) -> Report<DefinitionData> {
    reported(call, |inputs, notices| {
        record(call, inputs, &req.agent, "Remove", notices, |repo, path| {
            removal(repo, &req.agent, path)
        })
    })
}

/// The report of `run`, with the notices raised along the way first.
fn reported(
    call: &Call,
    run: impl FnOnce(&Inputs, &mut Vec<Diagnostic>) -> Result<Report<DefinitionData>, GraphError>,
) -> Report<DefinitionData> {
    let inputs = match Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(e) => return crate::op::failed(e),
    };
    let mut notices = Vec::new();
    let mut report = run(&inputs, &mut notices).unwrap_or_else(crate::op::failed);
    notices.append(&mut report.diagnostics);
    report.diagnostics = notices;
    report
}

/// The definition folder of the graph at `root`, refused when it, or
/// `.mdkg`, is a link or a file.
pub fn directory(root: &Path) -> Result<PathBuf, GraphError> {
    let mdkg = root.join(".mdkg");
    regular_dir(&mdkg)?;
    let dir = mdkg.join("agents");
    regular_dir(&dir)?;
    Ok(dir)
}

/// Agent `name`'s definition file in the graph at `root`: the candidate
/// a definition command edits, never an authority read.
pub fn path(root: &Path, name: &str) -> Result<PathBuf, GraphError> {
    agent::check_name(name).map_err(run_error)?;
    Ok(directory(root)?.join(format!("{name}.json")))
}

fn regular_dir(path: &Path) -> Result<bool, GraphError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(run_error(RunError::usage(
            "usage.invalid_arguments",
            format!("{} must be a directory, not a link or file", path.display()),
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(run_error(RunError::io(
            "can't inspect agent definitions",
            e,
        ))),
    }
}

/// A definition file's JSON: a regular file of at most 1 MiB, unchecked.
fn read(path: &Path, name: &str) -> Result<Value, GraphError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| run_error(RunError::io("can't inspect agent definition", e)))?;
    if !meta.is_file() {
        return Err(bad_agent(
            name,
            format!("{} must be a regular file", path.display()),
        ));
    }
    let bytes = mdkg_coord_sqlite::git::read_capped(path, CAP as u64 + 1)
        .map_err(|e| run_error(RunError::io("can't read agent definition", e)))?;
    if bytes.len() > CAP {
        return Err(bad_agent(name, "agent definition exceeds 1 MiB"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| bad_agent(name, format!("{} isn't JSON: {e}", path.display())))
}

/// The bytes a definition is written as.
fn bytes(name: &str, definition: &Value) -> Result<Vec<u8>, GraphError> {
    let mut bytes = serde_json::to_vec_pretty(definition).map_err(|e| bad_agent(name, e))?;
    bytes.push(b'\n');
    if bytes.len() > CAP {
        return Err(bad_agent(name, "agent definition exceeds 1 MiB"));
    }
    Ok(bytes)
}

/// Publishes `bytes` as `name`'s definition in a checkout, whole: adding
/// never overwrites a definition, and replacing checks first that the one
/// there is a regular file.
fn write(root: &Path, name: &str, bytes: &[u8], replace: bool) -> Result<(), GraphError> {
    let path = path(root, name)?;
    let dir = path.parent().expect("a definition has a folder");
    let io = |what: &'static str| move |e| run_error(RunError::io(what, e));
    fs::create_dir_all(dir).map_err(io("can't create agent definitions folder"))?;
    if replace
        && !fs::symlink_metadata(&path)
            .map_err(io("can't inspect agent definition"))?
            .is_file()
    {
        return Err(bad_agent(
            name,
            format!("{} must be a regular file", path.display()),
        ));
    }
    let temp = dir.join(format!(".{}.tmp", uuid::Uuid::now_v7()));
    let result = (|| {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(io("can't create agent definition"))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(io("can't write agent definition"))?;
        if replace {
            fs::rename(&temp, &path)
        } else {
            fs::hard_link(&temp, &path)
        }
        .map_err(io("can't publish agent definition"))
    })();
    let _ = fs::remove_file(temp);
    result
}

/// `value` checked as `name`'s definition: the kernel's record, then the
/// launcher's section by the host's launcher, which gives back the
/// definition it writes. With no launcher, the section is kept as given
/// and the record's default `reports_to` written out.
///
/// What the launcher gives back is checked as the kernel's record again,
/// and must hold the record it was given: a launcher owns only its
/// section, so one that returns no object, or changes the schema, the
/// role or `reports_to`, is refused and nothing is written.
fn checked(call: &Call, name: &str, value: Value) -> Result<Value, GraphError> {
    let split = Definition::split(name, &value)?;
    let mut value = match call.host().launcher_definition {
        Some(check) => {
            let given = check(name, value)?;
            if Definition::split(name, &given)?.record != split.record {
                return Err(bad_agent(
                    name,
                    "the launcher's check changed the kernel's record (schema, role or \
                     reports_to); a launcher owns only its own section",
                ));
            }
            given
        }
        None => value,
    };
    if let Some(object) = value.as_object_mut() {
        object
            .entry("reports_to")
            .or_insert(Value::String(split.record.reports_to));
    }
    Ok(value)
}

/// No definition of `name` to `what` (edit, remove): nothing to act on,
/// exit 3. The agent may still be saved or registered, so this names the
/// definition, not the agent (review of 26581a80).
fn no_definition(name: &str, what: &str) -> GraphError {
    GraphError::not_found(
        Code::RunUnknownAgent,
        format!("no definition named {name} to {what}"),
    )
    .with_hint(format!(
        "`{BIN} agents status` lists the agents; `{BIN} agents add {name} --harness <harness> \
         --role <role>` creates a definition"
    ))
}

/// The definition `req` makes of what's there: a definition (edit's, or
/// `--file`'s), or a legacy inline entry to copy, with the fields given
/// applied, checked whole.
fn proposed(
    call: &Call,
    repo: &Repo,
    path: &Path,
    req: &DefineRequest,
    edit: bool,
) -> Result<Change, GraphError> {
    let name = req.agent.as_str();
    let exists = fs::symlink_metadata(path).is_ok();
    if !edit && exists {
        return Err(bad_agent(
            name,
            "definition already exists; use agents edit",
        ));
    }
    // Edit needs something to edit, `--file` or not: a definition, or a
    // legacy inline entry to copy (review of 26581a80).
    let inline = if edit && !exists {
        // The committed config, as written: the graph ref's in ref mode,
        // read through the checkout (the cache is no worktree). No other
        // agent's definition is read or checked: launcher fields are the
        // host's launcher's, which checks only this agent's, below.
        let root = if repo.mode.is_some() {
            &repo.top
        } else {
            &repo.root
        };
        let config = mdkg_session::orchestration::authority(root)
            .map_err(run_error)?
            .config;
        Some(
            config
                .get("agents")
                .and_then(|v| v.get(name))
                .cloned()
                .ok_or_else(|| no_definition(name, "edit"))?,
        )
    } else {
        None
    };
    // A file is checked whole before the fields apply, so only a complete
    // file repairs an invalid definition.
    let mut value = if let Some(file) = &req.file {
        let file = match call.caller().and_then(|c| c.cwd.as_deref()) {
            Some(cwd) => cwd.join(file),
            None => file.clone(),
        };
        checked(call, name, read(&file, name)?)?
    } else if let Some(inline) = inline {
        inline
    } else if edit {
        checked(call, name, read(path, name)?)?
    } else {
        serde_json::json!({})
    };
    let object = value
        .as_object_mut()
        .ok_or_else(|| bad_agent(name, "must be an object"))?;
    object.insert("schema".into(), Value::String(agent::SCHEMA.into()));
    for field in &req.unset {
        if !UNSETTABLE.contains(&field.as_str()) {
            return Err(bad_agent(name, format!("{field} can't be unset")));
        }
        object.remove(field);
    }
    if req.worktree {
        object.remove("cwd");
    }
    if req.cwd.is_some() {
        object.remove("worktree");
    }
    let mut set = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            object.insert(key.into(), value);
        }
    };
    for (key, value) in [
        ("harness", &req.harness),
        ("role", &req.role),
        ("model", &req.model),
        ("effort", &req.effort),
        ("base", &req.base),
        ("instructions", &req.instructions),
        ("reports_to", &req.reports_to),
        ("goal", &req.goal),
        ("extends", &req.extends),
        ("mode", &req.mode),
        ("sandbox", &req.sandbox),
        ("approvals", &req.approvals),
    ] {
        set(key, value.clone().map(Value::String));
    }
    set(
        "cwd",
        req.cwd
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| bad_agent(name, e))?,
    );
    set("worktree", req.worktree.then_some(Value::Bool(true)));
    set(
        "wake_kinds",
        req.wake_kinds
            .as_ref()
            .map(|kinds| serde_json::json!(kinds)),
    );
    if let Some(policy) = &req.policy {
        set(
            "policy",
            Some(serde_json::from_str(policy).map_err(|e| bad_agent(name, e))?),
        );
    }
    if let Some(delivery) = &req.delivery {
        let policy = object
            .entry("policy")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| bad_agent(name, "policy must be an object"))?;
        policy.insert("shape".into(), Value::String(delivery.clone()));
    }
    Ok(Change::Write {
        definition: checked(call, name, value)?,
        replace: edit && exists,
    })
}

/// `rm`'s change: the definition file goes, refused when there is none or
/// when a legacy inline entry would take its place.
fn removal(repo: &Repo, name: &str, path: &Path) -> Result<Change, GraphError> {
    // The config agents are read from: the graph ref's committed one in
    // ref mode (this checkout's may not exist), else this checkout's file
    // (review of 73189c1d).
    let ref_mode = repo.mode.is_some();
    let raw = || -> Result<Value, GraphError> {
        if ref_mode {
            return Ok(mdkg_session::orchestration::authority(&repo.top)
                .map_err(run_error)?
                .config);
        }
        let config = repo.root.join(".mdkg/config.json");
        serde_json::from_slice(&fs::read(&config).map_err(|e| bad_agent(name, e))?)
            .map_err(|e| bad_agent(name, e))
    };
    // Where to remove an inline entry. `agents edit` would copy it to a
    // file and leave it, so it isn't offered.
    let remove_entry = if ref_mode {
        format!(
            "remove agents.{name} from the graph ref's .mdkg/config.json: edit it in the \
             registered graph checkout and commit it there"
        )
    } else {
        format!("remove agents.{name} from .mdkg/config.json and commit it")
    };
    let inline = |raw: &Value| raw.get("agents").and_then(|v| v.get(name)).is_some();
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // No file: say whether a legacy inline entry is what's there
        // (review of 26581a80).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(if inline(&raw()?) {
                GraphError::not_found(
                    Code::RunUnknownAgent,
                    format!("agents.{name} has no definition file, only a legacy inline entry"),
                )
                .with_hint(remove_entry)
            } else {
                no_definition(name, "remove")
            });
        }
        Err(e) => return Err(bad_agent(name, e)),
    };
    if !meta.is_file() {
        return Err(bad_agent(name, "definition must be a regular file"));
    }
    // Removing a file must not silently reactivate an older inline entry.
    if inline(&raw()?) {
        return Err(
            bad_agent(name, "remove the deprecated inline config entry first")
                .with_hint(remove_entry),
        );
    }
    Ok(Change::Remove)
}

/// Refuses a change to a definition's authority fields (env, sandbox,
/// approvals) from inside an agent turn, against the committed definition,
/// never a mutable edit candidate, so a person can still replace an
/// invalid definition from a file. The committed definitions come from
/// where the graph's authority lives: the graph ref in ref mode, read
/// through the checkout, else this checkout's graph. A failed read is
/// reported as itself; only a changed authority field is refused as one.
fn check_authority_fields(
    call: &Call,
    repo: &Repo,
    actor: &str,
    name: &str,
    after: Option<&Value>,
) -> Result<(), GraphError> {
    // A person's terminal stays usable while an unrelated worker runs in
    // the same checkout; markers, the caller's live actor and its ancestry
    // still refuse.
    let why = match crate::mail::actor::outside_turns(call, actor) {
        Ok(()) => return Ok(()),
        Err(crate::mail::actor::Outside::Unknown(what)) => what,
        Err(crate::mail::actor::Outside::InATurn) => "the caller runs inside an agent's turn",
    };
    let root = if repo.mode.is_some() {
        &repo.top
    } else {
        &repo.root
    };
    let authority = mdkg_session::orchestration::authority(root).map_err(run_error)?;
    let before = authority
        .definitions
        .get(name)
        .map(|definition| &definition.value)
        .unwrap_or(&Value::Null);
    if crate::config::set::authority_fields_changed(before, after.unwrap_or(&Value::Null)) {
        return Err(crate::config::set::authority_field_refused(why));
    }
    Ok(())
}

/// The coordinator store, opened after the request's checks under the
/// call's own upgrade policy (`StoreOpening::Handler`).
fn opened_store(
    call: &Call,
    repo: &Repo,
    notices: &mut Vec<Diagnostic>,
) -> Result<Store, GraphError> {
    let store = call.graph()?.open_store()?.ok_or_else(|| {
        crate::kernel::store_error(mdkg_coord_sqlite::StoreError::WritesForbidden, call.root())
    })?;
    notices.extend(crate::store::upgrade_notices(&store));
    Ok(repo.configure_store(store))
}

/// A definition write under way: the graph, the definition file and the
/// lease it's written under.
struct Writing<'a> {
    call: &'a Call,
    repo: Repo,
    name: &'a str,
    path: PathBuf,
    actor: String,
    scope: mdkg_coord::Scope,
    lease: mdkg_coord::LeaseId,
    now: u64,
    message: String,
}

/// What a write made: the commit, its changesets and the definition.
type Made = (String, Vec<String>, Option<Value>);

impl Writing<'_> {
    /// Releases the write's lease: a change that recorded nothing, or one
    /// that failed, leaves no changeset holding it.
    fn release(&self, store: &mut Store) -> Result<(), GraphError> {
        let outcome = store
            .execute(&Command::Release {
                owner: self.actor.clone(),
                lease: self.lease.clone(),
                now: self.now,
            })
            .map_err(store_error)?;
        if let Outcome::Refused { error } = outcome {
            return Err(crate::leases::model::refusal(&error));
        }
        Ok(())
    }

    fn leases(&self) -> [(String, mdkg_coord::Scope); 1] {
        [(self.lease.to_string(), self.scope.clone())]
    }
}

/// The lease a write claimed, released when this drops unless the write
/// made what it reports ([`Unmade::made`]): on every other exit, a
/// panic's unwind included (AGENTSUNWIND), so a host check that panics
/// never leaves the name leased until its TTL. A lease the actor held
/// before the write is never released, and a failed release is ignored,
/// as the Err path always did: the write's own error is what's reported.
struct Unmade<'s, 'w, 'c> {
    w: &'w Writing<'c>,
    store: &'s mut Store,
    claimed: bool,
}

impl Unmade<'_, '_, '_> {
    /// The write made what it reports: its changeset holds the lease, or
    /// it released the lease itself.
    fn made(mut self) {
        self.claimed = false;
    }
}

impl Drop for Unmade<'_, '_, '_> {
    fn drop(&mut self) {
        if self.claimed {
            let _ = self.w.release(self.store);
        }
    }
}

/// Writes `name`'s definition as `change` makes it, under an exclusive
/// lease on the file, so another staged definition can never be absorbed:
/// committed in a checkout, published on the graph ref in ref mode, where
/// the definition is read from the graph cache, never the checkout's
/// files or HEAD (edd-01a18867 row 25). `action` names the commit.
fn record(
    call: &Call,
    inputs: &Inputs,
    name: &str,
    action: &str,
    notices: &mut Vec<Diagnostic>,
    change: impl FnOnce(&Repo, &Path) -> Result<Change, GraphError>,
) -> Result<Report<DefinitionData>, GraphError> {
    use crate::leases::repo::{check_scope_text, require_writable};

    if call.read_only() {
        return Err(GraphError::usage(
            Code::StoreReadOnly,
            "a definition change writes, and the graph is open read-only; nothing was written",
        )
        .with_hint("run it on a graph opened for writes"));
    }
    let repo = inputs.repo(call.root())?;
    require_writable(&repo.top, repo.mode.is_some())?;
    // In a checkout the change is committed under the graph writer's
    // lock, from before the definition is read to the commit, unless this
    // thread holds it already.
    let _writer = match repo.mode {
        None => mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
            .map_err(RunError::into_graph_error)?,
        Some(_) => None,
    };
    let path = path(&repo.root, name)?;
    let relative = format!(".mdkg/agents/{name}.json");
    crate::record::edits::refuse_linked_folders(&repo.root, &relative)?;
    let scope = repo.leaf(&relative)?;
    check_scope_text(&scope)?;
    let actor = repo.actor(inputs.actor.clone());
    crate::mail::check_actor_mailbox(&actor, true)?;
    let held = crate::leases::holds::require_authority_hold(
        &repo,
        &actor,
        &scope,
        None,
        inputs.clock,
        &inputs.env,
        notices,
    )?;
    let mut store = opened_store(call, &repo, notices)?;
    let now = inputs.clock.now_ms;
    repo.observe(&mut store, now)?;
    let (lease, taken) = leased(&repo, &mut store, inputs, &actor, &scope, name)?;
    let w = Writing {
        call,
        repo,
        name,
        path,
        actor,
        scope,
        lease,
        now,
        message: format!("{action} agent {name}"),
    };
    let change = |repo: &Repo, path: &Path| {
        let proposed = change(repo, path)?;
        let after = match &proposed {
            Change::Write { definition, .. } => Some(definition),
            Change::Remove => None,
        };
        check_authority_fields(call, repo, &w.actor, name, after)?;
        Ok::<_, GraphError>(proposed)
    };
    let unmade = Unmade {
        w: &w,
        store: &mut store,
        claimed: taken,
    };
    let made = match w.repo.mode.clone() {
        Some(mode) => published(&w, &mode, &mut *unmade.store, inputs, change, notices),
        None => committed(&w, &mut *unmade.store, change),
    };
    let (commit, changesets, definition) = made?;
    unmade.made();
    let mut report = Report::ok(DefinitionData {
        agent: name.into(),
        path: w.path.clone(),
        commit,
        changesets,
        definition,
    });
    report
        .diagnostics
        .extend(crate::record::done::release_at_authority(
            &w.repo,
            &w.actor,
            &w.scope,
            held.as_ref(),
            &inputs.env,
        ));
    Ok(report)
}

/// The actor's exclusive lease on the definition file: one it holds
/// already, reused and then committed (refused when another session than
/// the call's holds it, before anything is written: LEASESESSION), else
/// one claimed now (`true`), within the lease cap.
fn leased(
    repo: &Repo,
    store: &mut Store,
    inputs: &Inputs,
    actor: &str,
    scope: &mdkg_coord::Scope,
    name: &str,
) -> Result<(mdkg_coord::LeaseId, bool), GraphError> {
    use crate::leases::model::{covering_lease, refusal};

    let state = store.coordinator().map_err(store_error)?;
    if let Some(lease) = covering_lease(&state, actor, scope) {
        crate::leases::engine::check_session(lease, inputs.env.session.as_deref())?;
        if lease.scope != *scope || lease.mode != Mode::Exclusive {
            return Err(GraphError::conflict(
                Code::CoordLeaseHeld,
                "definition changes need an exclusive lease on the definition file",
            )
            .with_hint("release the covering or shared lease, then retry"));
        }
        return Ok((lease.id.clone(), false));
    }
    let claim = Command::Claim {
        owner: actor.to_owned(),
        scope: scope.clone(),
        mode: Mode::Exclusive,
        now: inputs.clock.now_ms,
        request: None,
        node: None,
        branch: None,
    };
    match crate::leases::cap::claim_within_cap(repo, store, claim)? {
        Outcome::Lease { lease } => Ok((lease, true)),
        Outcome::Refused { error } => Err(refusal(&error)),
        _ => Err(bad_agent(name, "definition lease wasn't granted")),
    }
}

/// Ref mode: the change published on the graph ref through the one write
/// path, read in the cache at the session's base under the lease.
fn published(
    w: &Writing<'_>,
    mode: &crate::leases::graph::RefMode,
    store: &mut Store,
    inputs: &Inputs,
    change: impl FnOnce(&Repo, &Path) -> Result<Change, GraphError>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Made, GraphError> {
    use crate::record::publish::{Effects, Publish, RequestIds, Wrote, prepare_record_publish};

    let fault = |step: &str| w.call.fault(step);
    let clock = || w.now;
    let mut fx = Effects {
        fault: &fault,
        notices: Vec::new(),
        lease_ttl_ms: inputs.clock.lease_ttl_ms,
        requests: RequestIds::default(),
        clock: &clock,
        session: inputs.env.session.clone(),
    };
    let mut changesets = Vec::new();
    let request = fx.requests.next_id();
    let wrote = prepare_record_publish(
        mode,
        store,
        (&request, "agents", &w.actor),
        |files, _| {
            // Nothing is written in the cache but through `files`.
            let definition = match change(&w.repo, &w.path)? {
                Change::Write { definition, .. } => {
                    files.write(w.scope.as_str(), &bytes(w.name, &definition)?)?;
                    Some(definition)
                }
                Change::Remove => {
                    files.delete(w.scope.as_str())?;
                    None
                }
            };
            w.call.fault("definition-written")?;
            Ok((
                Publish {
                    message: w.message.clone(),
                    leases: vec![w.lease.to_string()],
                    allowed: vec![w.scope.clone()],
                    trailers: Vec::new(),
                },
                definition,
            ))
        },
        |store, prepared| {
            let source = mdkg_coord::Source {
                commit: prepared.commit.clone(),
                branch: mode.graph.name.clone(),
            };
            changesets = crate::record::edits::record_changesets(
                &w.repo,
                store,
                &w.actor,
                &w.leases(),
                &[],
                &source,
                w.now,
                None,
                None,
            )?;
            Ok(())
        },
        &mut fx,
    );
    notices.append(&mut fx.notices);
    Ok(match wrote? {
        Wrote::Done(definition, Some(written)) => (written.receipt.commit, changesets, definition),
        // Nothing changed: no changeset holds the lease.
        Wrote::Done(definition, None) => {
            w.release(store)?;
            (mode.commit(), Vec::new(), definition)
        }
        Wrote::Already(written) => (written.receipt.commit, Vec::new(), None),
    })
}

/// Checkout mode: the change written in the checkout and committed. A
/// failure before the commit puts the file back; a commit is never undone.
fn committed(
    w: &Writing<'_>,
    store: &mut Store,
    change: impl FnOnce(&Repo, &Path) -> Result<Change, GraphError>,
) -> Result<Made, GraphError> {
    let (name, path) = (w.name, w.path.as_path());
    // Read only under the lease, without following a definition symlink.
    let before = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Some(fs::read(path).map_err(|e| bad_agent(name, e))?),
        Ok(_) => return Err(bad_agent(name, "definition must be a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(bad_agent(name, e)),
    };
    let (definition, new) = match change(&w.repo, path)? {
        Change::Write {
            definition,
            replace,
        } => {
            let new = bytes(name, &definition)?;
            (Some((definition, replace)), Some(new))
        }
        Change::Remove => (None, None),
    };
    // In the shared graph checkout, a crash from the write to the commit
    // would leave the definition changed and freeze every graph writer:
    // the journal lets the next one put it back. It goes when this write
    // ends.
    let _journal = mdkg_session::install::worktree::journal_graph_write(
        &w.repo.top,
        &[mdkg_session::install::worktree::JournalChange {
            path,
            old: before.as_deref(),
            new: new.as_deref(),
        }],
    )
    .map_err(RunError::into_graph_error)?;
    let definition = match (definition, &new) {
        (Some((definition, replace)), Some(new)) => {
            write(&w.repo.root, name, new, replace)?;
            Some(definition)
        }
        _ => {
            fs::remove_file(path).map_err(|e| bad_agent(name, e))?;
            None
        }
    };
    let mut made = false;
    let recorded = (|| {
        // The same crash boundary as node writes. Returned failures roll
        // back below; a process exit leaves D12's observed state and
        // operator recovery guidance intact.
        w.call.fault("definition-written")?;
        // Removing a hand-created, untracked definition changes no Git
        // content. Like a no-op edit, report HEAD without a new commit.
        if definition.is_none()
            && mdkg_coord_sqlite::git::files_under(&w.repo.top, w.scope.as_str())
                .map_err(git_error)?
                .is_empty()
        {
            let head = mdkg_coord_sqlite::git::head(&w.repo.top).map_err(git_error)?;
            w.release(store)?;
            return Ok((head.commit, Vec::new()));
        }
        crate::record::edits::commit_and_record(
            &w.repo,
            store,
            &w.actor,
            &w.leases(),
            &[],
            &w.message,
            w.now,
            None,
            None,
        )
        .map(|r| (r.commit, r.changesets))
        .map_err(|(error, committed)| {
            // A recorded Git commit is never undone, even when the
            // coordinator couldn't record it. Precommit errors roll back.
            made = committed;
            error
        })
    })();
    match recorded {
        Ok((commit, changesets)) => Ok((commit, changesets, definition)),
        Err(error) => {
            if !made {
                let restored = match &before {
                    Some(bytes) => crate::record::edits::atomic_write(path, bytes),
                    None => fs::remove_file(path),
                };
                if let Err(restore) = restored {
                    return Err(bad_agent(
                        name,
                        format!(
                            "{}; restoring definition failed: {restore}",
                            error.diagnostic.message
                        ),
                    ));
                }
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use serde_json::json;

    use super::*;
    use crate::{CallInputs, Caller, Kernel, OpenOptions, Options};

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A committed checkout-mode graph, removed when dropped.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("mdkg-definition-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
            let config = json!({
                "schema_version": 3, "format_version": "0.7",
                "graph_id": "01920000-0000-7000-8000-0000000000cd",
                "work": {"location": "git"}
            });
            std::fs::write(dir.join(".mdkg/config.json"), config.to_string()).unwrap();
            std::fs::write(dir.join(".gitignore"), ".mdkg/index/\n").unwrap();
            git(&dir, &["init", "-q", "-b", "main"]);
            git(&dir, &["config", "user.name", "Test"]);
            git(&dir, &["config", "user.email", "test@example.invalid"]);
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "-q", "-m", "seed"]);
            Self(dir)
        }

        /// A call on `op` in a kernel whose host passes `launcher`, as
        /// `operator`.
        fn call(
            &self,
            op: &str,
            launcher: Option<LauncherCheck>,
        ) -> (Call, &'static crate::OpSpec) {
            let op = crate::registry::find(op).unwrap();
            let options = Options {
                launcher_definition: launcher,
                ..Options::default()
            };
            let graph = Kernel::new(options)
                .open_for(&self.0, OpenOptions::default(), op, &CallInputs::default())
                .unwrap();
            let call = graph
                .call(Caller {
                    actor: Some("operator".into()),
                    ..Caller::this_process()
                })
                .unwrap();
            (call, op)
        }

        /// A call on `op` on the graph opened read-only.
        fn read_only_call(&self, op: &str) -> (Call, &'static crate::OpSpec) {
            let op = crate::registry::find(op).unwrap();
            let graph = Kernel::new(Options::default())
                .open_for(
                    &self.0,
                    OpenOptions::default().read_only(true),
                    op,
                    &CallInputs::default(),
                )
                .unwrap();
            let call = graph
                .call(Caller {
                    actor: Some("operator".into()),
                    ..Caller::this_process()
                })
                .unwrap();
            (call, op)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(format!(".mdkg/agents/{name}.json"))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The split puts `schema`, `role` and `reports_to` in the kernel's
    /// record and every other field in the launcher's section, as given;
    /// the record's checks refuse a wrong schema, an unknown role, an agent
    /// reporting to itself and a reserved or malformed name.
    #[test]
    fn the_split_checks_the_record_and_keeps_the_section_as_given() {
        let value = json!({
            "schema": agent::SCHEMA, "harness": "any-launcher", "role": "reviewer",
            "model": "m", "sandbox": {"not": "the kernel's"}
        });
        let split = Definition::split("rev", &value).unwrap();
        assert_eq!(split.record.role, Some(Role::Reviewer));
        assert_eq!(split.record.reports_to, "orchestrator");
        assert_eq!(
            Value::Object(split.launcher),
            json!({"harness": "any-launcher", "model": "m", "sandbox": {"not": "the kernel's"}})
        );
        for (name, bad) in [
            ("rev", json!({"schema": "other"})),
            ("rev", json!({"schema": agent::SCHEMA, "role": "boss"})),
            ("rev", json!({"schema": agent::SCHEMA, "reports_to": "rev"})),
            ("rev", json!([])),
            ("defaults", json!({"schema": agent::SCHEMA})),
            ("../up", json!({"schema": agent::SCHEMA})),
        ] {
            assert!(Definition::split(name, &bad).is_err(), "{name}: {bad}");
        }
    }

    /// READSEAM R1: the committed records are read from the record only.
    /// A launcher field the kernel doesn't know leaves them readable, and
    /// a legacy inline entry is split with its schema implied and a null
    /// `reports_to` read as none; a record that doesn't validate refuses.
    #[test]
    fn committed_records_read_only_the_record() {
        use mdkg_graph::graphref::{Authority, Def};
        let def = |value: Value, inline: bool| Def {
            blob: "fixture".into(),
            value,
            inline,
        };
        let mut authority = Authority {
            source: "graph:fixture".into(),
            graph_ref: None,
            commit: "fixture".into(),
            graph_id: "fixture".into(),
            config: json!({}),
            definitions: std::collections::BTreeMap::from([
                (
                    "file".into(),
                    def(
                        json!({"schema": agent::SCHEMA, "role": "worker", "reports_to": "lead",
                               "mode": "not-a-mode-any-launcher-runs"}),
                        false,
                    ),
                ),
                (
                    "inl".into(),
                    def(json!({"role": "reviewer", "reports_to": null}), true),
                ),
            ]),
            agents: Box::default(),
        };
        let read = records(&authority).unwrap();
        assert_eq!(read["file"].reports_to, "lead");
        assert_eq!(read["file"].role, Some(Role::Worker));
        assert_eq!(read["inl"].reports_to, "orchestrator");
        assert_eq!(read["inl"].schema, agent::SCHEMA);
        for (name, bad, inline) in [
            ("file", json!({"role": "worker"}), false),
            ("inl", json!({"role": "boss"}), true),
            ("inl", json!({"reports_to": "inl"}), true),
        ] {
            authority
                .definitions
                .insert(name.into(), def(bad.clone(), inline));
            assert!(records(&authority).is_err(), "{name}: {bad}");
            authority.definitions.remove(name);
        }
        // READSEAM F1: a refusal names the agent and the field, never the
        // value. Assembled, never whole in source.
        let planted = format!("{}{}", "ghp_", "Q7rT2vX9mK4pL8wN3sY6bD1fH5jG0cZa");
        for (field, bad) in [
            ("role", json!(planted)),
            ("reports_to", json!({"token": planted})),
            ("schema", json!(planted)),
        ] {
            for inline in [false, true] {
                let mut value = json!({"schema": agent::SCHEMA, "role": "worker"});
                value[field] = bad.clone();
                let split = if inline {
                    Definition::split_inline("leaky", &value)
                } else {
                    Definition::split("leaky", &value)
                };
                let d = split.unwrap_err().diagnostic;
                let text = format!("{} {:?}", d.message, d.hint);
                assert!(text.contains(&format!("agents.leaky: {field}")), "{text}");
                assert!(!text.contains(&planted), "{field}: {text}");
            }
        }
        let launcher = launcher_refused(
            "leaky",
            bad_agent("leaky", format!("harness {planted} is unknown")),
        );
        assert!(!launcher.diagnostic.message.contains(&planted));
        assert!(launcher.diagnostic.message.contains("agents.leaky"));
        authority.config = json!({"agents": 7});
        assert!(records(&authority).is_err());
    }

    fn refuse(name: &str, _: Value) -> Result<Value, GraphError> {
        Err(bad_agent(name, "the launcher refuses it"))
    }

    fn fill(_: &str, mut value: Value) -> Result<Value, GraphError> {
        value["mode"] = json!("auto");
        Ok(value)
    }

    fn add_req(name: &str) -> DefineRequest {
        DefineRequest {
            agent: name.into(),
            harness: Some("not-a-harness-the-kernel-knows".into()),
            role: Some("worker".into()),
            model: Some("m".into()),
            ..DefineRequest::default()
        }
    }

    /// `agents.add`, `edit` and `rm` run as their handlers: with no
    /// launcher the section is committed as given (the kernel never reads
    /// it); a host's launcher check refuses before anything is written, or
    /// gives back the definition that is written; rm removes the file.
    #[test]
    fn definition_ops_run_as_their_handlers_with_the_hosts_launcher_check() {
        let f = Fixture::new("ops");
        let (call, op) = f.call("agents.add", None);
        assert!(op.handler.is_some());
        let r = call.run_as::<_, DefinitionData>(op.name, add_req("w1"));
        assert!(r.failure.is_none(), "{:?}", r.diagnostics);
        let data = r.data.unwrap();
        assert_eq!(data.changesets.len(), 1);
        let written: Value = serde_json::from_slice(&std::fs::read(f.file("w1")).unwrap()).unwrap();
        assert_eq!(written["harness"], "not-a-harness-the-kernel-knows");
        assert_eq!(written["reports_to"], "orchestrator");
        assert_eq!(Some(&written), data.definition.as_ref());

        let (call, op) = f.call("agents.add", Some(refuse));
        let r = call.run_as::<_, DefinitionData>(op.name, add_req("w2"));
        assert!(r.failure.is_some());
        assert!(!f.file("w2").exists());

        let (call, op) = f.call("agents.edit", Some(fill));
        let req = DefineRequest {
            agent: "w1".into(),
            unset: vec!["model".into()],
            ..DefineRequest::default()
        };
        let r = call.run_as::<_, DefinitionData>(op.name, req.clone());
        assert!(r.failure.is_none(), "{:?}", r.diagnostics);
        let written: Value = serde_json::from_slice(&std::fs::read(f.file("w1")).unwrap()).unwrap();
        assert_eq!(written["mode"], "auto");
        assert!(written.get("model").is_none());

        let req = DefineRequest {
            agent: "w1".into(),
            unset: vec!["role".into()],
            ..DefineRequest::default()
        };
        assert!(
            call.run_as::<_, DefinitionData>(op.name, req.clone())
                .failure
                .is_some(),
            "role isn't unsettable"
        );

        let (call, op) = f.call("agents.rm", None);
        let r = call.run_as::<_, DefinitionData>(op.name, RemoveRequest { agent: "w1".into() });
        assert!(r.failure.is_none(), "{:?}", r.diagnostics);
        assert!(!f.file("w1").exists());
    }

    /// A read-only call writes nothing: no definition file, no store, no
    /// commit. A request naming nobody (an empty or null agent, an empty
    /// `reports_to`) is refused, never read as the caller or a default.
    #[test]
    fn a_read_only_call_or_a_request_naming_nobody_writes_nothing() {
        let f = Fixture::new("refusals");
        let head = || {
            let out = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&f.0)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let before = head();
        let (call, op) = f.read_only_call("agents.add");
        let r = call.run_as::<_, DefinitionData>(op.name, add_req("ro"));
        assert!(r.failure.is_some(), "a read-only add is refused");
        assert!(!f.file("ro").exists());
        assert!(
            !f.0.join(".git/mdkg/coord.sqlite").exists(),
            "no store opened for writes"
        );

        let (call, op) = f.call("agents.add", None);
        let mut empty = add_req("");
        assert!(
            call.run_as::<_, DefinitionData>(op.name, empty.clone())
                .failure
                .is_some()
        );
        empty = DefineRequest {
            reports_to: Some(String::new()),
            ..add_req("w3")
        };
        assert!(
            call.run_as::<_, DefinitionData>(op.name, empty.clone())
                .failure
                .is_some()
        );
        assert!(!f.file("w3").exists());
        for body in [
            json!({"agent": null}),
            json!({}),
            json!({"agent": "w4", "unset": null}),
        ] {
            assert!(
                serde_json::from_value::<DefineRequest>(body.clone()).is_err(),
                "{body}"
            );
        }
        assert!(serde_json::from_value::<RemoveRequest>(json!({"agent": null})).is_err());
        let (call, op) = f.call("agents.rm", None);
        let r = call.run_as::<_, DefinitionData>(
            op.name,
            RemoveRequest {
                agent: String::new(),
            },
        );
        assert!(r.failure.is_some());
        assert_eq!(head(), before, "nothing was committed");
    }

    /// The handler's JSON, as every interface prints it, decodes back as
    /// the data the CLI's text printers read.
    #[test]
    fn the_handlers_json_decodes_as_definition_data() {
        let f = Fixture::new("json");
        let (call, op) = f.call("agents.add", None);
        let request = mdkg_ops::Request {
            op: op.name,
            body: json!({"agent": "w5", "harness": "h", "role": "worker"}),
        };
        let r = call.run(op.name, &request);
        assert!(r.failure.is_none(), "{:?}", r.diagnostics);
        let data: DefinitionData = serde_json::from_value(r.data.unwrap()).unwrap();
        assert_eq!(data.agent, "w5");
        assert_eq!(data.definition.unwrap()["harness"], "h");
    }

    fn swap_role(_: &str, mut value: Value) -> Result<Value, GraphError> {
        value["role"] = json!("reviewer");
        Ok(value)
    }

    fn self_report(name: &str, mut value: Value) -> Result<Value, GraphError> {
        value["reports_to"] = json!(name);
        Ok(value)
    }

    fn not_an_object(_: &str, _: Value) -> Result<Value, GraphError> {
        Ok(json!(["not", "a", "definition"]))
    }

    /// A launcher check that changes the kernel's record (the role, a
    /// `reports_to` naming the agent itself) or gives back no object is
    /// refused, and nothing is written (review 1 F2).
    #[test]
    fn a_launcher_check_that_changes_the_record_is_refused() {
        let f = Fixture::new("misbehaving");
        let checks: [LauncherCheck; 3] = [swap_role, self_report, not_an_object];
        for check in checks {
            let (call, op) = f.call("agents.add", Some(check));
            let r = call.run_as::<_, DefinitionData>(op.name, add_req("w6"));
            assert!(r.failure.is_some(), "{:?}", r.diagnostics);
            assert!(!f.file("w6").exists());
        }
    }

    fn panics(_: &str, _: Value) -> Result<Value, GraphError> {
        panic!("a host's launcher check panics")
    }

    /// AGENTSUNWIND R1: a launcher check that panics inside `agents.add`
    /// leaves no lease on the definition file, so the next add of the
    /// same name is granted its lease and commits.
    #[test]
    fn a_launcher_check_that_panics_leaves_no_lease_behind() {
        let f = Fixture::new("unwind");
        let (call, op) = f.call("agents.add", Some(panics));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            call.run_as::<_, DefinitionData>(op.name, add_req("w7"))
        }));
        assert!(unwound.is_err(), "the launcher check panicked");
        drop(call);
        assert!(!f.file("w7").exists());

        let (call, op) = f.call("agents.add", None);
        {
            let store = call.graph().unwrap().open_store().unwrap().unwrap();
            let state = store.coordinator().unwrap();
            let left: Vec<_> = state
                .leases()
                .filter(|l| l.status == mdkg_coord::Status::Active)
                .filter(|l| l.scope.as_str().ends_with(".mdkg/agents/w7.json"))
                .collect();
            assert!(left.is_empty(), "lease left after the unwind: {left:?}");
        }
        let r = call.run_as::<_, DefinitionData>(op.name, add_req("w7"));
        assert!(r.failure.is_none(), "{:?}", r.diagnostics);
        assert_eq!(r.data.unwrap().changesets.len(), 1);
        assert!(f.file("w7").exists());
    }

    /// Editing a legacy inline agent reads no other agent's definition: a
    /// definition whose launcher fields only its own host's launcher
    /// knows doesn't stop it, and the edit's own launcher check is the
    /// host's (review 1 F1).
    #[test]
    fn editing_a_legacy_entry_never_checks_another_agents_launcher_fields() {
        let f = Fixture::new("legacy");
        let (call, op) = f.call("agents.add", None);
        let r = call.run_as::<_, DefinitionData>(op.name, add_req("custom"));
        assert!(r.failure.is_none(), "{:?}", r.diagnostics);
        let config_path = f.0.join(".mdkg/config.json");
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        config["agents"] = json!({"legacy": {"harness": "host-only", "role": "worker"}});
        std::fs::write(&config_path, config.to_string()).unwrap();
        git(&f.0, &["commit", "-qam", "legacy inline agent"]);
        let (call, op) = f.call("agents.edit", Some(fill));
        let req = DefineRequest {
            agent: "legacy".into(),
            instructions: Some("copied to its file".into()),
            ..DefineRequest::default()
        };
        let r = call.run_as::<_, DefinitionData>(op.name, req.clone());
        assert!(r.failure.is_none(), "{:?}", r.diagnostics);
        let written: Value =
            serde_json::from_slice(&std::fs::read(f.file("legacy")).unwrap()).unwrap();
        assert_eq!(written["harness"], "host-only");
        assert_eq!(written["mode"], "auto", "the host's check ran");
    }
}
