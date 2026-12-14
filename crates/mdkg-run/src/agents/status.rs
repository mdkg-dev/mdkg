//! `agents status`: each agent the graph knows, its supervisor and turns,
//! and the machine's supervisors, receivers, builds and waits. Reads only,
//! except where its readers note otherwise.

use std::path::{Path, PathBuf};

use crate::harness::Adapted as _;
use crate::policy::Policy;
use crate::supervise::{self, Guard};
use crate::{receiver, state};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::GraphError;
use mdkg_session::builds::Build;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{EffectiveAgentData, effective_agent};
use super::{config, receipt_warning};
use mdkg_api::agents::{
    bad_agent, configured, display_error, graph_id, graph_ref, in_git, known, redact_diagnostic,
    run_error,
};
use mdkg_api::mail::leasewait::{self, WaitingLeaseRequest};
use mdkg_api::redact::{display_text, redact_display};
use mdkg_api::{Call, Mode, op};

/// The serve tests pause the next status read at its first checkpoint.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod test_points {
    use std::cell::RefCell;

    thread_local! {
        static CHECKPOINT: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    pub fn before_checkpoint(hook: impl FnOnce() + 'static) {
        CHECKPOINT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn fire() {
        if let Some(hook) = CHECKPOINT.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

/// One agent in `agents status`.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentStatus {
    pub name: String,
    /// Layered file definition for the next preparation; saved state fields
    /// below continue to describe the last prepared agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<EffectiveAgentData>,
    /// Named in the config's `agents`.
    pub configured: bool,
    /// Defined by its own file, `.mdkg/agents/<name>.json` (then
    /// `effective` is its layered definition), rather than inline in the
    /// config.
    pub file_backed: bool,
    /// Has saved machine-local runtime state.
    pub known: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<mdkg_session::Harness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<mdkg_session::Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    pub turns: u64,
    #[serde(serialize_with = "serialize_status_policy")]
    pub policy: Policy,
    /// Which environment its turns start with: `allowlist`, `inherit`
    /// (`env.inherit: true`, the launcher's whole environment less provider
    /// keys), or `session` for an interactive receiver. Names only, never
    /// values (crate::env in mdkg-run).
    pub env_mode: EnvMode,
    /// Threads the loop guard pauses now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused: Vec<String>,
    /// Why this agent's config or policy can't run, if it can't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// Latest advisory receipt; delivery failure never makes this agent unrunnable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<crate::turn::receipt::delivery::DeliveryStatus>,
    /// Why the local receipt status could not be read, distinct from no receipt yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_problem: Option<String>,
    /// Its allow rules that are never passed to its harness: unreadable,
    /// or letting mdkg run with open arguments, each with what to allow
    /// instead. Read against this binary; a turn reads them against the
    /// `--binary` it runs, and its report names any it drops.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_allow: Vec<crate::profile::DroppedAllow>,
    /// The account its turns would bill now, from its harness's own login
    /// check and the Keychain's list (no key is read). Absent under
    /// `--no-probe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<crate::auth::AuthStatus>,
    /// The key, offered or marked: after a usage limit, the `agents use-key`
    /// command to bill the next turn on it; a mark waiting for that turn;
    /// or a mark held because it couldn't be recorded durably. Absent
    /// under `--no-probe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<String>,
    /// What a client needs to re-attach: `stopped`, `idle`,
    /// `running`, `draining` or `paused` (an open set).
    pub state: String,
    /// The supervisor running it, or the last one whose record names it
    /// when that one is gone (`stale`); null when none.
    pub supervisor: Option<crate::turn::observe::SupervisorView>,
    /// The turn running now; null when none.
    pub current_turn: Option<crate::turn::observe::CurrentTurn>,
    /// The last turn that isn't running; null when none.
    pub last_turn: Option<crate::turn::observe::LastTurn>,
    /// Its turns whose harness may still run, from their live-turn
    /// records: `live`, `orphaned` (no launcher runs it) or `uncertain`,
    /// with the harness's pid, and `run.harness_orphaned` for the last two,
    /// when no new turn of the agent starts until it ends. Empty when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_turns: Vec<mdkg_session::seam::classify::HarnessTurn>,
    /// How its last supervisor ended, while none runs it: `reason` is
    /// `cap` (`--max-turns` reached), `once`, `manual` (a `manual`
    /// trigger: a watch runs it no turns), `mode_changed` (its receiver
    /// changed mode), `drained` (`agents stop`, as of the drain), `signal`
    /// (SIGTERM, turns finished) or `failed` (with `code`). Only for the
    /// agent's latest watch, once it's finished.
    /// Absent while a supervisor runs it, and when none recorded an exit
    /// (never run, or killed outright: SIGKILL, SIGINT, a crash), so a
    /// reason is never guessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<LastExit>,
    /// The turn lease a turn couldn't give back as it ended (its release
    /// failed, as a busy store's `coord.store_failed` does): it may still
    /// be held, so the next turn's start releases it first. Absent once a
    /// turn holds the lease again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_lease_unreleased: Option<TurnLeaseUnreleased>,
    /// Its supervisor's wakes refused at admission, every one with the same
    /// code (a worker's worktree switched to another branch:
    /// `run.branch_refused`). The first sent one fault to `reports_to`.
    /// Absent once a turn is admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refused>,
    /// The position `agents logs <agent> --follow --after` takes to pick up
    /// from this snapshot: never "from now", so a turn that starts or ends
    /// in between is still delivered.
    pub follow_from: String,
    /// A worker's branch against mainRef (ref mode): absent when
    /// there's no mainRef here, or no worktree yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_base: Option<CodeBase>,
}

/// How an agent's last supervisor ended (`agents status`'s `last_exit`).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LastExit {
    pub supervisor_id: String,
    pub reason: supervise::registry::ExitReason,
    /// The failure's diagnostic code, with `failed` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// When it exited (RFC 3339).
    pub at: String,
}

/// A turn lease release that failed (`agents status`'s
/// `turn_lease_unreleased`).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TurnLeaseUnreleased {
    /// The failed release's diagnostic code.
    pub code: String,
    pub message: String,
    /// When the release failed (RFC 3339).
    pub at: String,
}

/// Wakes refused at admission (`agents status`'s `refused`).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Refused {
    /// The refusal's diagnostic code.
    pub code: String,
    pub message: String,
    /// What fixes it, as the refusal says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The first refused wake of the series (RFC 3339).
    pub since: String,
    /// The latest one (RFC 3339).
    pub at: String,
    /// How many wakes in a row were refused.
    pub count: u64,
}

/// How a worker's branch stands against the code base it follows.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CodeBase {
    /// mainRef's full name.
    pub main_ref: String,
    /// Commits on the worker's branch that mainRef lacks.
    pub ahead: u64,
    /// Commits on mainRef that the worker's branch lacks.
    pub behind: u64,
}

/// One warning per agent whose turns inherit the launcher's whole
/// environment: `env.inherit: true`, or run by a live supervisor from a
/// build before 0.7.2 (`untracked`). By name.
fn inherit_warnings(agents: &[AgentStatus], untracked: &[String]) -> Vec<String> {
    let mut warnings: Vec<String> = agents
        .iter()
        .filter(|a| a.env_mode == EnvMode::Inherit)
        .map(|a| {
            format!(
                "agent {} has env.inherit: its turns get the launcher's whole environment, so every credential the launcher's shell exports reaches it; to apply a change, publish it where agents read their config (in checkout mode, run `{BIN} agents edit` in the graph checkout or with `--root` naming it; in ref mode, from any checkout), restart `agents up` (a one-shot `--once` pass keeps the policies it read at start until it ends), then check each agent's `env_mode` and `policy.env.allow` in `agents status --json`, which reads the config from the same place",
                a.name
            )
        })
        .collect();
    warnings.extend(untracked.iter().map(|name| {
        format!(
            "agent {name} runs in a supervisor not confirmed as 0.7.2 or later (an older build, or one that couldn't register), whose turns may get the launcher's whole environment; restart `agents up` with this build"
        )
    }));
    warnings
}

fn serialize_status_policy<S: serde::Serializer>(
    policy: &Policy,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut value = serde_json::to_value(policy).map_err(serde::ser::Error::custom)?;
    redact_display(&mut value, "/agents/status/policy");
    value.serialize(serializer)
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StatusData {
    /// The event stream's head, read with this snapshot: `msg watch
    /// --after` it to see every change since. Absent without a store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_cursor: Option<String>,
    pub agents: Vec<AgentStatus>,
    pub config_warnings: Vec<String>,
    /// The central record of agent threads, every harness's, newest first:
    /// interactive sessions their hooks keep (working while in a turn, idle
    /// after it), and threads `agents attach` keeps while it runs.
    pub threads: Vec<crate::hooks::Thread>,
    pub receivers: Vec<ReceiverStatus>,
    /// Registered launcher and MCP processes whose build-record locks are held.
    pub processes: Vec<crate::builds::Process>,
    /// Mixed builds, changed executables, or unreadable process build records.
    pub build_warnings: Vec<String>,
    /// Durable watches, including interrupted actors without runtime state.
    pub progress: Vec<ProgressStatus>,
    /// Each login's last usage-limit reading, by login: one per harness
    /// the agents use, null with a reason when none was kept.
    pub limits: Vec<crate::turn::limit::LoginStatus>,
    /// Kept limit readings that couldn't be read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limit_problems: Vec<String>,
    /// Where the store's doorbell is, or why waiters poll it. Absent
    /// without a store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<WakeStatus>,
    /// Lease requests still unanswered about a lease their holder still
    /// holds, everyone's, oldest first, with how long each has waited and
    /// whether that's past `orchestration.lease_requests.stale_after_minutes`.
    /// Read only: the notices are sent at turn admission.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lease_requests: Vec<WaitingLeaseRequest>,
    /// Present only when the graph config wasn't read: run in a graph
    /// checkout that needs repair, whose config can't be trusted. Why,
    /// and the fields that hold defaults instead of the configuration
    /// ([`UNREAD_FIELDS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_unread: Option<mdkg_session::install::worktree::ConfigUnread>,
}

/// The fields of `agents status` that come from the graph config, so hold
/// defaults when it isn't read: each agent's definition, whether config
/// names it, its policy and what's derived from it (environment mode,
/// loop-guard pauses, problem, login and billing checks, allow rules not
/// yet made), its last exit (read with the graph's id, which is config),
/// durable progress, config warnings and the stale mark of a lease
/// request (its age is config). `agents` itself lists only agents with
/// saved state, receivers or a live supervisor.
pub const UNREAD_FIELDS: &[&str] = &[
    "agents",
    "agents[].effective",
    "agents[].configured",
    "agents[].file_backed",
    "agents[].policy",
    "agents[].env_mode",
    "agents[].paused",
    "agents[].problem",
    "agents[].auth",
    "agents[].billing",
    "agents[].dropped_allow",
    "agents[].last_exit",
    "progress",
    "config_warnings",
    "lease_requests[].stale",
];

/// The store's doorbell, as waiters find it: the folder their sockets are
/// in, or why they poll the store instead.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WakeStatus {
    /// The folder waiters' sockets are in; absent when they poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// The folder is a short one under the runtime folder, since sockets
    /// beside the store would be longer than the OS allows.
    pub short: bool,
    /// Why waiters poll the store; absent when there is a doorbell folder.
    /// It is this command's view: a waiter with `MDKG_WAKE=poll`, or one
    /// that can't bind in the folder, polls even when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polling: Option<String>,
    /// How many live waiters' sockets the folder holds now: a supervisor
    /// waiting on the doorbell has one; none means every waiter polls.
    pub bound: usize,
    /// One line for people.
    pub summary: String,
}

fn wake_status(store: &Path) -> WakeStatus {
    use mdkg_api::wake::{Place, bound, place};
    let at = place(store);
    let live = at.folder().map_or(0, bound);
    let summary = match at.folder() {
        Some(_) if live > 0 => format!("{}; {live} waiting on it now", at.describe()),
        Some(_) => format!(
            "{}; none waiting on it now (a waiter that can't bind there, or runs with MDKG_WAKE=poll, polls)",
            at.describe()
        ),
        None => at.describe(),
    };
    WakeStatus {
        folder: at.folder().map(|f| f.display().to_string()),
        short: matches!(at, Place::Short { .. }),
        polling: match &at {
            Place::Polling(why) => Some(why.clone()),
            _ => None,
        },
        bound: live,
        summary,
    }
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProgressStatus {
    pub agent: String,
    /// A watch held the existing progress lock during this snapshot.
    pub active: bool,
    /// Display only; the versioned progress record validates independently.
    pub record: Option<Value>,
    pub current_store: Option<String>,
    pub archive: Option<PathBuf>,
    pub problem: Option<String>,
    pub repair: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceiverStatus {
    pub actor: String,
    pub route: Option<receiver::route::Route>,
    pub problem: Option<String>,
}

/// The environment an agent's turns start with, as `agents status` and
/// `doctor` report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnvMode {
    /// Only the allowlist and the policy's `env.allow`.
    Allowlist,
    /// The launcher's whole environment, less provider keys (`env.inherit`).
    Inherit,
    /// An interactive receiver: mdkg delivers into a session someone
    /// started, which has that person's environment.
    Session,
}

impl EnvMode {
    pub fn of(policy: crate::env::Mode, interactive: bool) -> Self {
        match (interactive, policy) {
            (true, _) => Self::Session,
            (false, crate::env::Mode::Allowlist) => Self::Allowlist,
            (false, crate::env::Mode::Inherit) => Self::Inherit,
        }
    }
}

/// Every agent `agents status` lists, in its order: the config's, then the
/// saved ones, the receivers' and the ones a live supervisor runs.
pub fn agent_names(
    cfg: &Value,
    dir: &Path,
    receiver_common: &Path,
    supervisors: &[supervise::registry::Found],
) -> Vec<String> {
    let mut names = configured(cfg);
    let others = known(dir)
        .into_iter()
        .chain(receiver::route::actors(receiver_common))
        .chain(
            supervisors
                .iter()
                .filter(|f| f.live)
                .flat_map(|f| f.record.agents.keys().cloned()),
        );
    for k in others {
        if !names.contains(&k) {
            names.push(k);
        }
    }
    names
}

/// An agent's name and its environment mode, or why it can't be read.
pub type EnvRow = (String, Result<EnvMode, String>);

/// Each agent's environment mode, by name (`doctor`), for the same agents
/// as `agents status`: its policy's `env`, `session` for an interactive
/// receiver, or why either can't be read. Names only.
pub fn env_modes(root: &Path, top: &Path) -> Result<Vec<EnvRow>, GraphError> {
    let snapshot = config(root)?;
    let cfg = &snapshot.effective.values;
    let dir = mdkg_session::state::run_dir(top).map_err(run_error)?;
    let common = mdkg_git::common_dir(top)
        .map_err(|e| run_error(mdkg_session::RunError::io("can't find git common dir", e)))?;
    let (supervisors, _) = supervise::registry::list(&dir).unwrap_or_default();
    // Read once for every agent: each load reads the graph's authority.
    let agent_cfg = crate::orchestration::load_agent_config(root);
    Ok(agent_names(cfg, &dir, &common, &supervisors)
        .into_iter()
        .map(|name| {
            let mode = Policy::for_agent(cfg, &name)
                .map_err(|e| e.message)
                .map(|p| {
                    // As `agents status` does: unreadable receiver
                    // evidence counts as headless, so the policy's mode
                    // is reported rather than a misleading "unreadable".
                    let interactive = receiver::mode_in(agent_cfg.as_ref(), &dir, &name)
                        .is_ok_and(|m| m == receiver::Mode::Interactive);
                    EnvMode::of(p.env.mode(), interactive)
                });
            (name, mode)
        })
        .collect())
}

/// The agents a live supervisor runs that aren't confirmed to start turns
/// with the policy's environment (`doctor`; see
/// [`supervise::registry::unconfirmed_env`]). Names only.
pub fn unconfirmed_env(top: &Path) -> Vec<String> {
    let Ok(dir) = mdkg_session::state::run_dir(top) else {
        return Vec::new();
    };
    let (found, _) = supervise::registry::list(&dir).unwrap_or_default();
    let processes = crate::builds::live(&dir)
        .map(|l| l.processes)
        .unwrap_or_default();
    supervise::registry::unconfirmed_env(&found, &processes)
}

/// `probe`: run each agent's harness login check, list the Keychain and
/// read its billing mark (`auth`, `billing`); without it, nothing but
/// mdkg's own records and git is read. A check's child takes its
/// variables, and its program override, from `child` alone
/// ([`mdkg_session::env::Source`]).
pub fn status(
    root: &Path,
    top: &Path,
    probe: bool,
    build: &Build,
    program: &Path,
    child: &mdkg_session::env::Source,
) -> Result<(StatusData, Vec<Diagnostic>), GraphError> {
    status_with(root, top, probe, build, program, child, None, &|| false)
}

/// [`status`]; with `config_unread` (why the graph config can't be
/// trusted, as in a graph checkout that needs repair), no graph config is
/// read: the agents are those with saved state, receivers or a live
/// supervisor, with no definition, policy or receiver mode from config,
/// no durable progress (its graph id is config), and lease requests
/// judged stale at the default age; `config_unread` in the data lists
/// those fields ([`UNREAD_FIELDS`]).
#[allow(clippy::too_many_arguments)]
pub fn status_with(
    root: &Path,
    top: &Path,
    probe: bool,
    build: &Build,
    program: &Path,
    child: &mdkg_session::env::Source,
    config_unread: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(StatusData, Vec<Diagnostic>), GraphError> {
    #[cfg(debug_assertions)]
    test_points::fire();
    if cancelled() {
        return Err(GraphError::conflict(Code::ApiDraining, "request cancelled"));
    }
    // Ref mode: each worker's lag behind mainRef. Settings that
    // can't be read leave it out; status still reports the rest.
    let main_ref = graph_ref(top).ok().flatten().and_then(|g| g.main_ref_base);
    let dir = mdkg_session::state::run_dir(top).map_err(run_error)?;
    let live = crate::builds::live(&dir).unwrap_or_else(|e| crate::builds::Live {
        problems: vec![e.message],
        ..Default::default()
    });
    let mut build_warnings = live.warnings(build);
    let snapshot = match config_unread {
        None => Some(config(root)?),
        Some(_) => None,
    };
    let unconfigured = Value::Null;
    let cfg = snapshot
        .as_ref()
        .map_or(&unconfigured, |s| &s.effective.values);
    let conf = configured(cfg);
    let receiver_common = mdkg_git::common_dir(top)
        .map_err(|e| run_error(mdkg_session::RunError::io("can't find git common dir", e)))?;
    let now = mdkg_format::time::now_ms();
    // The stream head first: a change after it is in the stream, and one
    // before it is in what's read below.
    let store = mdkg_api::store::store_path(top).ok().filter(|p| p.exists());
    let event_cursor = store
        .as_ref()
        .and_then(|p| mdkg_api::events::log_head(p).ok());
    let wake = store.as_deref().map(wake_status);
    let (supervisors, _) = supervise::registry::list(&dir).unwrap_or_default();
    // A supervisor older than the store says so once in its record: its
    // mail looks are CLI reads at the safety poll until it restarts.
    build_warnings.extend(supervise::registry::store_newer(&supervisors));
    // For last_exit's watch check; without it, no exit is shown.
    let graph = config_unread
        .is_none()
        .then(|| graph_id(root, top).ok())
        .flatten();
    let names = agent_names(cfg, &dir, &receiver_common, &supervisors);
    // Each agent's receiver mode reads this, loaded once: each load reads
    // the graph's authority with git (20 s for 150 agents, read per agent).
    let agent_cfg = match config_unread {
        None => crate::orchestration::load_agent_config(root),
        Some(why) => Err(mdkg_session::RunError::failure(
            Code::GraphNeedsRepair.as_str(),
            why.to_owned(),
        )),
    };
    // The turns whose harness may still run, read once (one `ps` at most).
    let mut harness_turns = mdkg_session::seam::classify::running(&receiver_common);
    let mut agents = Vec::new();
    // Each harness the agents use, as made or configured: its login's
    // limit is shown even before a reading is kept.
    let mut harnesses: Vec<mdkg_session::Harness> = Vec::new();
    for name in names {
        if cancelled() {
            return Err(GraphError::conflict(Code::ApiDraining, "request cancelled"));
        }
        let st = mdkg_session::state::load::<state::AgentState>(&dir, &name)
            .ok()
            .flatten();
        let effective = snapshot.as_ref().and_then(|s| effective_agent(s, &name));
        let file_backed = snapshot
            .as_ref()
            .is_some_and(|s| s.definition_names.contains(&name));
        let (policy, problem) = match Policy::for_agent(cfg, &name) {
            Ok(p) => {
                let problem = p.check_supported(&name).err().map(|e| e.message);
                (p, problem)
            }
            Err(e) => (Policy::default(), Some(e.message)),
        };
        let paused = policy
            .loop_guard
            .map(|g| Guard::load(&dir, &name).paused(&g, now))
            .unwrap_or_default();
        // Its harness: as made, or as the config will make it.
        let harness = st.as_ref().map(|s| s.spec.harness).or_else(|| {
            cfg.get("agents")
                .and_then(|a| a.get(&name))
                .and_then(|e| e.get("harness"))
                .and_then(Value::as_str)
                .and_then(mdkg_session::Harness::parse)
        });
        harnesses.extend(harness);
        // Where its turns will run: as made, else its configured `cwd`
        // (from the launcher's checkout, as `agents up` reads it), else
        // the launcher's checkout.
        let cwd = st.as_ref().map_or_else(
            || {
                cfg.get("agents")
                    .and_then(|a| a.get(&name))
                    .and_then(|e| e.get("cwd"))
                    .and_then(Value::as_str)
                    .map_or_else(|| top.to_path_buf(), |c| top.join(c))
            },
            |s| s.spec.cwd.clone(),
        );
        let auth = harness.filter(|_| probe).map(|h| {
            crate::auth::status(
                h,
                &h.program_in(child),
                &cwd,
                &policy.auth,
                &crate::auth::KeySource::in_source(child),
                &crate::env::Environment::new(h, &policy.env).from_source(child.clone()),
            )
        });
        // As made, else the config's `allow`, which will make it: a
        // cloned repository's rules are named before any turn runs.
        let dropped_allow = crate::profile::dropped_allow(
            &st.as_ref().map_or_else(
                || configured_allow(cfg.get("agents").and_then(|a| a.get(&name))),
                |s| s.spec.allow.clone(),
            ),
            program,
        );
        let dropped_allow = dropped_allow
            .into_iter()
            .map(|mut dropped| {
                dropped.rule = display_text(&dropped.rule);
                dropped.fix = display_text(&dropped.fix);
                dropped
            })
            .collect();
        let (receipt, receipt_problem) = match crate::turn::receipt::delivery::latest(&dir, &name) {
            Ok(receipt) => (
                receipt.map(|mut receipt| {
                    receipt.error = receipt.error.map(|e| display_text(&e));
                    receipt
                }),
                None,
            ),
            Err(e) => (None, Some(e.message)),
        };
        let billing = harness
            .filter(|_| probe)
            .and_then(|h| crate::auth::billing_note(&dir, &name, h, &policy.auth))
            .map(|b| display_text(&b));
        // Its turns' live records: a `live` one shows a turn running even
        // to a reader whose `ps` can't see the launcher, and names the
        // harness's pid and group.
        let live = harness_turns.remove(&name).unwrap_or_default();
        let view = crate::turn::observe::agent_with(
            &dir,
            &name,
            &supervisors,
            !paused.is_empty(),
            &live,
            cancelled,
        )?;
        let code_base = main_ref.as_deref().and_then(|main| {
            let st = st
                .as_ref()
                .filter(|s| s.spec.role == mdkg_session::Role::Worker)?;
            let pin = st.spec.pinned.as_ref()?;
            let (main_ref, ahead, behind) = crate::turn::follow::lag(pin, main)?;
            Some(CodeBase {
                main_ref,
                ahead,
                behind,
            })
        });
        // Shown unless a live supervisor runs it, undrained, and only
        // while its record names the agent's current, finished watch:
        // a later run hides an older reason, nothing to clear.
        let last_exit = (!supervise::registry::holds(&supervisors, &name))
            .then(|| {
                let progress = graph
                    .and_then(|g| mdkg_session::progress::inspect(&dir, g, &name).ok())
                    .flatten();
                supervise::registry::current_exit(&dir, &name, progress.as_ref())
            })
            .flatten()
            .map(|e| LastExit {
                supervisor_id: e.supervisor_id,
                reason: e.reason,
                code: e.code,
                at: mdkg_format::time::rfc3339_ms(e.at_ms),
            });
        let turn_lease_unreleased =
            crate::state::read_release_failure(&dir, &name).map(|f| TurnLeaseUnreleased {
                code: display_text(&f.code),
                message: display_text(&f.message),
                at: mdkg_format::time::rfc3339_ms(f.at_ms),
            });
        let refused = crate::state::read_refusal(&dir, &name).map(|r| Refused {
            code: display_text(&r.code),
            message: display_text(&r.message),
            hint: r.hint.as_deref().map(display_text),
            since: mdkg_format::time::rfc3339_ms(r.since_ms),
            at: mdkg_format::time::rfc3339_ms(r.at_ms),
            count: r.count,
        });
        agents.push(AgentStatus {
            code_base,
            last_exit,
            turn_lease_unreleased,
            refused,
            state: view.state,
            supervisor: view.supervisor.map(|mut s| {
                s.compare_build(build);
                s
            }),
            current_turn: view.current_turn,
            last_turn: view.last_turn,
            harness_turns: live,
            follow_from: view.follow_from,
            effective,
            auth,
            billing,
            configured: conf.contains(&name),
            file_backed,
            known: st.is_some(),
            harness: st.as_ref().map(|s| s.spec.harness),
            role: st.as_ref().map(|s| s.spec.role),
            cwd: st.as_ref().map(|s| s.spec.cwd.clone()),
            turns: st.as_ref().map_or(0, |s| s.turns),
            env_mode: EnvMode::of(
                policy.env.mode(),
                receiver::mode_in(agent_cfg.as_ref(), &dir, &name)
                    .is_ok_and(|m| m == receiver::Mode::Interactive),
            ),
            name,
            policy,
            paused,
            problem: problem.map(|p| display_text(&p)),
            receipt,
            receipt_problem: receipt_problem.map(|p| display_text(&p)),
            dropped_allow,
        });
    }
    let threads = mdkg_git::common_dir(top)
        .map(|c| crate::hooks::threads(&c))
        .unwrap_or_default();
    let common = mdkg_git::common_dir(top)
        .map_err(|e| run_error(mdkg_session::RunError::io("can't find git common dir", e)))?;
    let receivers = receiver::route::actors(&common)
        .into_iter()
        .map(|actor| {
            let (route, problem) = match receiver::route::snapshot(&common, &actor) {
                Ok(route) => (route, None),
                Err(e) => (None, Some(e.message)),
            };
            ReceiverStatus {
                actor,
                route,
                problem,
            }
        })
        .collect();
    // An unreadable progress inventory must remain visible without hiding
    // unrelated threads, receivers, and build diagnostics. This is display
    // only; startup and recovery still propagate the same refusal.
    let (progress, mut diagnostics) =
        match config_unread.map_or_else(|| progress_status(root, top), |_| Ok(Vec::new())) {
            Ok(progress) => (progress, Vec::new()),
            Err(error) => {
                let mut diagnostic = *error.diagnostic;
                diagnostic.severity = Severity::Warning;
                (Vec::new(), vec![diagnostic])
            }
        };
    let mut config_warnings: Vec<String> = snapshot
        .iter()
        .flat_map(|s| &s.warnings)
        .map(|w| display_text(&w.to_string()))
        .collect();
    config_warnings.extend(inherit_warnings(
        &agents,
        &supervise::registry::unconfirmed_env(&supervisors, &live.processes),
    ));
    harnesses.sort();
    harnesses.dedup();
    let (limits, limit_problems) = crate::turn::limit::status(&dir, &harnesses);
    let lease_requests = match store.as_deref() {
        Some(path) => leasewait::report_at(path, top, now, cfg).unwrap_or_else(|e| {
            let mut d = *e.diagnostic;
            d.severity = Severity::Warning;
            d.message = format!("waiting lease requests weren't read: {}", d.message);
            diagnostics.push(d);
            Vec::new()
        }),
        None => Vec::new(),
    };
    Ok((
        StatusData {
            lease_requests,
            limits,
            limit_problems: limit_problems.iter().map(|p| display_text(p)).collect(),
            event_cursor,
            agents,
            config_warnings,
            threads,
            receivers,
            processes: live.processes,
            build_warnings,
            progress,
            wake,
            config_unread: config_unread.map(|why| mdkg_session::install::worktree::ConfigUnread {
                reason: display_text(why),
                unavailable: UNREAD_FIELDS.iter().map(|f| (*f).to_owned()).collect(),
            }),
        },
        diagnostics,
    ))
}

/// `agents status`' request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusRequest {
    /// Skip the harness login checks and the Keychain: read only mdkg's
    /// own records and git.
    #[serde(default)]
    pub no_probe: bool,
}

/// `agents status` on the call's graph: [`status`], with the build the
/// kernel's host gave and the program the launcher names to its agents
/// ([`crate::program::this_binary`]), and its warnings ([`warnings`]); every
/// diagnostic is shown redacted ([`redact_diagnostic`]).
///
/// In checkout mode, a graph checkout that needs repair leaves it
/// answering, for every interface alike, with the repair state as a
/// `graph.needs_repair` warning. Run in the graph checkout itself while
/// its config can't be trusted, it reads none of that config
/// ([`status_with`]), a second warning names what it left out, and the
/// data's `config_unread` lists those fields. Writes stay refused by the
/// write gate.
pub(crate) fn handle(call: &Call, req: &StatusRequest) -> mdkg_ops::Report<StatusData> {
    use mdkg_ops::GraphRef as _;
    if let Err(e) = in_git(call) {
        return op::failed(e);
    }
    let repair = match call.mode() {
        Ok(Mode::Checkout) => mdkg_session::install::worktree::repair_status(call.top()),
        Ok(_) => Ok(None),
        Err(e) => return op::failed(e),
    };
    let repair = match repair {
        Ok(repair) => repair,
        Err(e) => return op::failed(run_error(e)),
    };
    let unread = repair
        .as_ref()
        .and_then(|state| state.config_unread_in(Some(call.top())));
    let mut report = report(status_with(
        call.root(),
        call.top(),
        !req.no_probe,
        call.build(),
        &crate::program::this_binary(),
        &call.env().child,
        unread.as_deref(),
        &|| call.cancelled(),
    ));
    if let Some(state) = &repair {
        let mut found = vec![state.warning()];
        found.extend(unread.as_deref().map(|why| {
            state.unread_warning(
                why,
                "configured agents, their definitions, policies and receiver modes, durable \
                 progress, and the configured age of a stale lease request",
            )
        }));
        for d in &mut found {
            redact_diagnostic(d);
        }
        found.append(&mut report.diagnostics);
        report.diagnostics = found;
    }
    report
}

/// [`status_with`]'s result as the operation reports it: every diagnostic
/// redacted, and [`warnings`] added.
fn report(
    result: Result<(StatusData, Vec<Diagnostic>), GraphError>,
) -> mdkg_ops::Report<StatusData> {
    match result {
        Err(e) => op::failed(display_error(e)),
        Ok((data, mut diagnostics)) => {
            for diagnostic in &mut diagnostics {
                redact_diagnostic(diagnostic);
            }
            diagnostics.extend(warnings(&data));
            mdkg_ops::Report {
                diagnostics,
                ..mdkg_ops::Report::ok(data)
            }
        }
    }
}

/// What `agents status` warns of beside its data, each redacted: an
/// agent's delivery receipt that failed or can't be read, a turn lease
/// not released as its turn ended, and an earlier turn whose harness runs
/// with no launcher or can't be shown gone, which holds the agent's next
/// turn.
pub fn warnings(data: &StatusData) -> Vec<Diagnostic> {
    let unreleased = data.agents.iter().filter_map(|agent| {
        let u = agent.turn_lease_unreleased.as_ref()?;
        Some(
            Diagnostic::new(
                Code::RunMailFailed,
                Severity::Warning,
                format!(
                    "{}: its turn lease wasn't released as a turn ended ({}, at {}): {}",
                    agent.name, u.code, u.at, u.message
                ),
            )
            .with_hint("the next turn's start releases it first; until then it may block a turn"),
        )
    });
    let held = data.agents.iter().flat_map(|agent| {
        agent
            .harness_turns
            .iter()
            .filter(|t| t.code.is_some())
            .map(move |t| {
                Diagnostic::new(
                    Code::RunHarnessOrphaned,
                    Severity::Warning,
                    format!(
                        "{}: its earlier turn {} is {}{}; no new turn starts until it ends",
                        agent.name,
                        t.turn_id,
                        t.state,
                        t.pid
                            .map(|p| format!(", harness pid {p}"))
                            .unwrap_or_default()
                    ),
                )
            })
    });
    data.agents
        .iter()
        .filter_map(|agent| {
            agent.receipt_problem.as_ref().map_or_else(
                || {
                    agent
                        .receipt
                        .as_ref()
                        .and_then(|r| receipt_warning(&agent.name, r))
                },
                |error| {
                    Some(Diagnostic::new(
                        Code::RunMailFailed,
                        Severity::Warning,
                        format!("{}: {error}", agent.name),
                    ))
                },
            )
        })
        .chain(unreleased)
        .chain(held)
        .map(|mut diagnostic| {
            redact_diagnostic(&mut diagnostic);
            diagnostic
        })
        .collect()
}

/// The allow rules an agent's config entry lists; anything that isn't a
/// string is left to `up`, which refuses the entry.
fn configured_allow(entry: Option<&Value>) -> Vec<String> {
    entry
        .and_then(|e| e.get("allow"))
        .and_then(Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .filter_map(|r| r.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Read-only snapshots; never open the writer or create a store for diagnostics.
pub fn progress_status(root: &Path, top: &Path) -> Result<Vec<ProgressStatus>, GraphError> {
    let dir = mdkg_session::state::run_dir(top).map_err(run_error)?;
    let names = supervise::progress::actors(&dir).map_err(run_error)?;
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let graph = graph_id(root, top)?;
    names.into_iter().map(|name| {
        let mut out = ProgressStatus { agent: name.clone(), active: false, record: None, current_store: None, archive: None, problem: None, repair: None };
        match supervise::progress::inspect_status(&dir, graph, &name) {
            Ok(Some(snapshot)) => {
                out.active = snapshot.active;
                let view = snapshot.recovery;
                out.current_store = Some(view.current_store_id());
                out.record = Some(serde_json::to_value(&view.record).map_err(|e| bad_agent(&name, e))?);
                out.archive = view.context_archive.clone();
                let error = view.require_current_store().err()
                    .or(view.archive_problem)
                    .or(snapshot.lock_problem)
                    .or_else(|| (!out.active).then(|| view.record.require_ready().err()).flatten());
                if let Some(error) = error { out.problem = Some(error.message); out.repair = error.hint; }
            }
            Ok(None) => (),
            Err(error) => { out.problem = Some(error.message); out.repair = error.hint.or_else(|| Some("preserve the progress file and restore a verified copy; do not reset its budget".into())); }
        }
        Ok(out)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::OPS;
    use crate::supervise::registry::Registered;
    use mdkg_api::{CallInputs, Caller, Kernel, OpenOptions, Options, Transport};

    fn build(commit: &str) -> Build {
        Build {
            version: "0.7.5".into(),
            commit: commit.into(),
            dirty: Some(false),
            built: "2026-11-13T00:00:00Z".into(),
        }
    }

    #[test]
    fn status_reads_both_windows_kept_by_the_api() {
        use crate::agents::limit_keep;
        use crate::turn::limit::{Reading as LimitReading, Window as LimitWindow};
        use mdkg_session::Harness;

        let dir = std::env::temp_dir().join(format!("mdkg-api-limit-{}", uuid::Uuid::now_v7()));
        let root = dir.join("project");
        std::fs::create_dir_all(root.join(".mdkg")).unwrap();
        std::fs::write(root.join(".mdkg/config.json"), "{}\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        crate::test_git::init(&dir, "main");
        git(&["add", "project/.mdkg/config.json"]);
        git(&["commit", "-q", "-m", "graph"]);

        let kernel = Kernel::new(Options::default());
        let graph = kernel.open(&root, OpenOptions::default()).unwrap();
        let five_hour = LimitWindow {
            window: "five_hour".into(),
            used_pct: Some(90.0),
            reset_at: Some("2026-11-18T18:00:00Z".into()),
            status: Some("allowed_warning".into()),
        };
        let weekly = LimitWindow {
            window: "weekly".into(),
            used_pct: Some(40.0),
            reset_at: Some("2026-11-22T00:00:00Z".into()),
            status: Some("allowed".into()),
        };
        let reading = LimitReading {
            window: Some(five_hour.window.clone()),
            used_pct: five_hour.used_pct,
            reset_at: five_hour.reset_at.clone(),
            status: five_hour.status.clone(),
            windows: vec![five_hour, weekly],
            reason: None,
        };
        limit_keep(&graph, Harness::Claude, "lane", 7, false, reading.clone()).unwrap();

        let (data, _) = status(
            graph.root(),
            graph.top(),
            false,
            &build(&"a".repeat(40)),
            Path::new("mdkg"),
            &mdkg_session::env::Source::Process,
        )
        .unwrap();
        assert!(data.limit_problems.is_empty(), "{:?}", data.limit_problems);
        let claude = data.limits.iter().find(|limit| limit.login == "claude");
        let kept = claude.and_then(|limit| limit.last.as_ref()).unwrap();
        assert_eq!(kept.harness, Harness::Claude);
        assert_eq!(kept.agent, "lane");
        assert_eq!(kept.turn, 7);
        assert!(!kept.reached);
        assert_eq!(kept.reading, reading);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A supervisor registers with the build compiled into it; then the
    /// binary on disk is replaced. `agents status`, read by the replacement
    /// (a different build), still reports the supervisor's recorded build
    /// and since when, and flags it naming both. Read by the same build,
    /// or by a host whose build is unknown, nothing is flagged.
    #[test]
    fn status_reports_the_recorded_build_and_flags_one_the_installed_binary_replaced() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-api-status-build-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(dir.join(".mdkg/config.json"), "{}\n").unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        crate::test_git::init(&dir, "main");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "graph"]);
        let root = std::fs::canonicalize(&dir).unwrap();
        let run = mdkg_session::state::run_dir(&root).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        let (started, installed) = (build(&"a".repeat(40)), build(&"b".repeat(40)));
        let reg = Registered::register(&run, &["alice".into()], Some(started.clone()), None)
            .unwrap()
            .expect("registered");
        let alice = |current: &Build| {
            let (data, _) = status(
                &root,
                &root,
                false,
                current,
                Path::new("mdkg"),
                &mdkg_session::env::Source::Process,
            )
            .unwrap();
            let a = data
                .agents
                .into_iter()
                .find(|a| a.name == "alice")
                .expect("alice");
            serde_json::to_value(a.supervisor.expect("supervisor")).unwrap()
        };

        let replaced = alice(&installed);
        assert_eq!(replaced["state"], "running", "{replaced}");
        assert_eq!(replaced["build"]["commit"], started.commit, "{replaced}");
        assert!(replaced["build_since"].is_string(), "{replaced}");
        assert_eq!(replaced["stale_build"]["running"]["commit"], started.commit);
        assert_eq!(
            replaced["stale_build"]["current"]["commit"],
            installed.commit
        );

        let same = alice(&started);
        assert!(same.get("stale_build").is_none(), "{same}");
        let unknown = Build {
            commit: "unknown".into(),
            built: "unknown".into(),
            dirty: None,
            ..installed
        };
        let host = alice(&unknown);
        assert!(host.get("stale_build").is_none(), "{host}");
        assert_eq!(host["build"]["commit"], started.commit, "{host}");

        drop(reg);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A host's set, given with its call, is all an `agents status` login
    /// check, and its
    /// Keychain ask, start from: the harness program the set names runs
    /// with the set's variables and none of this process's, and no key
    /// reaches either child, though the agent inherits.
    #[test]
    fn a_hosts_set_is_all_the_login_check_and_keychain_ask_take() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mdkg-probe-env-{}", uuid::Uuid::now_v7()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        crate::test_git::init(&dir, "main");
        let config = serde_json::json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": uuid::Uuid::now_v7().to_string(),
            "agents": {"lane": {
                "harness": "claude",
                "policy": {"env": {"inherit": true}},
            }},
        });
        std::fs::write(dir.join(".mdkg/config.json"), config.to_string()).unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "c"]);
        let script = |name: &str, body: &str| {
            let path = bin.join(name);
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\n/usr/bin/env > '{}'\n{body}\n",
                    bin.join(format!("{name}.env")).display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let claude = script(
            "claude",
            r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
        );
        let security = script("security", "exit 1");
        let home = dir.join("home");
        let fake = concat!("not-", "a-key");
        let given: Vec<(OsString, OsString)> = [
            ("PATH", OsString::from("/usr/bin:/bin")),
            ("HOME", home.clone().into()),
            ("GIVEN_ONLY", "yes".into()),
            ("MDKG_RUN_CLAUDE", claude.into()),
            ("MDKG_RUN_SECURITY", security.into()),
            ("ANTHROPIC_API_KEY", fake.into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v))
        .collect();

        // Through the kernel, as an in-process host calls: the set rides
        // on the call's environment.
        let mut options = Options::default();
        options.launcher_ops = OPS;
        let kernel = Kernel::new(options);
        let graph = kernel.open(&dir, OpenOptions::default()).unwrap();
        // The call names its actor: this process's `MDKG_ACTOR` is set in
        // an agent's turn and unset in CI, and the op needs one.
        let caller = Caller {
            actor: Some("launcher".into()),
            ..Caller::this_process()
        };
        // Field by field: `CallInputs` is non-exhaustive outside this crate.
        let mut inputs = CallInputs::default();
        inputs.env.child = mdkg_session::env::Source::Given(given.clone());
        let call = graph
            .call_via_with(caller, None, Transport::Library, None, inputs)
            .unwrap();
        let op = OPS.iter().find(|op| op.name == "agents.status").unwrap();
        let report = call.run_as::<_, StatusData>(op.name, StatusRequest::default());
        let Some(data) = report.data else {
            panic!("status: {:?} {:?}", report.failure, report.diagnostics);
        };
        let lane = data.agents.iter().find(|a| a.name == "lane").unwrap();
        // The set's program ran: this process's `claude` wasn't asked.
        let auth = lane.auth.as_ref().expect("probed");
        assert_eq!(auth.source, "subscription", "{auth:?}");
        assert!(!auth.key_in_keychain);

        let read = |name: &str| -> std::collections::BTreeMap<String, String> {
            std::fs::read_to_string(bin.join(format!("{name}.env")))
                .unwrap()
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        };
        // What `sh` sets of its own, beside what the child was given.
        let shell = ["PWD", "OLDPWD", "SHLVL", "_"];
        let given_names: Vec<String> = given
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        let check = read("claude");
        for k in check.keys() {
            assert!(
                given_names.contains(k) || shell.contains(&k.as_str()),
                "the login check took {k}, which the set doesn't hold"
            );
        }
        // The set's HOME, a fresh folder, never this process's own.
        assert_eq!(check["HOME"], home.to_string_lossy());
        assert_eq!(check["GIVEN_ONLY"], "yes", "inherit takes the whole set");
        assert!(!check.contains_key("ANTHROPIC_API_KEY"));
        let ask = read("security");
        for k in ask.keys() {
            assert!(
                ["PATH", "HOME", "MDKG_RUN_CLAUDE", "MDKG_RUN_SECURITY"].contains(&k.as_str())
                    || shell.contains(&k.as_str()),
                "the Keychain ask took {k}"
            );
        }
        assert_eq!(ask["HOME"], home.to_string_lossy());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_interactive_receiver_reports_its_session_whatever_the_policy() {
        use crate::env::Mode;
        assert_eq!(EnvMode::of(Mode::Allowlist, false), EnvMode::Allowlist);
        assert_eq!(EnvMode::of(Mode::Inherit, false), EnvMode::Inherit);
        assert_eq!(EnvMode::of(Mode::Allowlist, true), EnvMode::Session);
        assert_eq!(EnvMode::of(Mode::Inherit, true), EnvMode::Session);
    }

    /// A committed checkout-mode graph naming `agents`.
    fn graph_naming(agents: &[&str]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mdkg-status-loads-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".mdkg")).expect("dir");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        crate::test_git::init(&dir, "main");
        let entries: serde_json::Map<String, Value> = agents
            .iter()
            .map(|a| ((*a).to_owned(), serde_json::json!({ "harness": "claude" })))
            .collect();
        let config = serde_json::json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": uuid::Uuid::now_v7().to_string(),
            "agents": entries,
        });
        std::fs::write(dir.join(".mdkg/config.json"), config.to_string()).expect("config");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "c"]);
        dir
    }

    #[test]
    fn agents_status_answers_with_a_writerless_guard_fifo() {
        use rustix::fs::{Mode, OFlags};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let dir = graph_naming(&["lane"]);
        let run = mdkg_session::state::run_dir(&dir).unwrap();
        let path = supervise::guard_path(&run, "lane");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );

        let root = dir.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = status(
                &root,
                &root,
                false,
                &build(&"a".repeat(40)),
                Path::new("mdkg"),
                &mdkg_session::env::Source::Given(Vec::new()),
            );
            tx.send(result).unwrap();
        });
        let limit = Duration::from_secs(1);
        let answer = rx.recv_timeout(limit);
        if matches!(&answer, Err(mpsc::RecvTimeoutError::Timeout)) {
            // Release a reader stuck in open, with a deadline for the writer too.
            let deadline = Instant::now() + limit;
            while matches!(
                rustix::fs::open(&path, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()),
                Err(rustix::io::Errno::NXIO)
            ) && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            if rx.recv_timeout(limit).is_ok() {
                worker.join().unwrap();
            }
            let _ = std::fs::remove_dir_all(&dir);
            panic!("agents status did not answer within one second");
        }
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let (data, _) = answer.unwrap().expect("agents status");
        assert!(data.agents.iter().any(|agent| agent.name == "lane"));
    }

    /// `agents status` and doctor's modes load the agent config, and so
    /// read the graph's authority, once per call, however many agents
    /// there are (each load was 0.1 s or more on a large graph).
    #[test]
    fn status_and_env_modes_load_the_agent_config_once_per_call() {
        use crate::orchestration::agent_config_loads;
        for agents in [&["one"][..], &["one", "two", "three", "four"][..]] {
            let dir = graph_naming(agents);
            let before = agent_config_loads();
            let (data, _) = status(
                &dir,
                &dir,
                false,
                &build(&"a".repeat(40)),
                Path::new("mdkg"),
                &mdkg_session::env::Source::Process,
            )
            .expect("status");
            assert_eq!(agent_config_loads() - before, 1, "status, {agents:?}");
            let listed = data.agents;
            assert_eq!(listed.len(), agents.len(), "{agents:?}");
            let before = agent_config_loads();
            let modes = env_modes(&dir, &dir).expect("modes");
            assert_eq!(agent_config_loads() - before, 1, "env_modes, {agents:?}");
            assert_eq!(modes.len(), agents.len(), "{agents:?}");
            std::fs::remove_dir_all(&dir).ok();
        }
    }
}
