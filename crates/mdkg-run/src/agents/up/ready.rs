//! `agents up`'s preparation: its checks of the arguments, the graph
//! checkout's sync, one read of the graph's authority, each selected
//! agent's policy, plan and invocation, and the progress locks it holds
//! until the invocation drains ([`ready`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use mdkg_api::GraphError;
use mdkg_api::agents::{bad_agent, configured, known, run_error, unknown_agent};
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_session::digest::terminal_safe;
use serde_json::Value;

use super::{Interface, Show, UpRequest};
use crate::orchestration::agent;
use crate::policy::Policy;
use crate::supervise::{self, Supervised};
use crate::watch::AgentArgs;
use crate::{AgentState, receiver};

/// A manual pass's flags that need a headless definition, refused for an
/// interactive receiver.
fn check_interactive_flags(name: &str, a: &UpRequest) -> Result<(), GraphError> {
    if let Some(flag) = [
        (a.fresh, "--fresh"),
        (a.dry_run, "--dry-run"),
        (a.prompt.is_some(), "--prompt"),
        (a.reply_kind.is_some(), "--reply-kind"),
        (a.keep_logs, "--keep-logs"),
        (a.allow_zen, "--allow-zen"),
        (a.binary.is_some(), "--binary"),
    ]
    .into_iter()
    .find_map(|(given, flag)| given.then_some(flag))
    {
        return Err(bad_agent(
            name,
            format!("{flag} requires a headless definition"),
        ));
    }
    Ok(())
}

fn check_invocation(
    record: &mdkg_session::progress::Record,
    invocation: &str,
) -> Result<(), GraphError> {
    record.require_ready().map_err(run_error)?;
    if !record.finished && record.invocation != invocation {
        return Err(bad_agent(
            &record.agent,
            format!(
                "unfinished supervisor invocation differs; inspect agents status, then run `{BIN} agents resume {}` to retain context and retire it",
                record.agent
            ),
        ));
    }
    Ok(())
}

fn recovery_up(prefix: &str, name: &str, a: &UpRequest) -> String {
    let mut words = vec![
        prefix.to_string(),
        "agents up".into(),
        mdkg_format::shell::hint_word(name),
    ];
    for (flag, enabled) in [
        ("--once", a.once),
        ("--fresh", a.fresh),
        ("--keep-logs", a.keep_logs),
        ("--allow-zen", a.allow_zen),
        ("--json", a.json),
    ] {
        if enabled {
            words.push(flag.into());
        }
    }
    for (flag, value) in [
        ("--max-turns", a.max_turns.map(|v| v.to_string())),
        ("--wait", a.wait.map(|v| v.to_string())),
        ("--prompt", a.prompt.clone()),
        ("--reply-kind", a.reply_kind.clone()),
        ("--limit", a.limit.map(|v| v.to_string())),
        ("--timeout", a.timeout.map(|v| v.to_string())),
        (
            "--binary",
            a.binary.as_ref().map(|p| p.to_string_lossy().into_owned()),
        ),
    ] {
        if let Some(value) = value {
            words.push(format!("{flag} {}", mdkg_format::shell::hint_word(&value)));
        }
    }
    words.join(" ")
}

/// A partial group finalization cannot authorize a fresh pass for its finished
/// members. No cohort record is needed: refuse mixed snapshots of this selected
/// invocation, both before preparation and again while every lock is held.
fn check_group_start(
    states: &[(&str, &str, Option<&mdkg_session::progress::Record>)],
    root: &Path,
    actor: &str,
    a: &UpRequest,
) -> Result<(), GraphError> {
    let matching: Vec<_> = states
        .iter()
        .filter_map(|(_, invocation, record)| record.filter(|r| r.invocation == *invocation))
        .collect();
    if !matching.iter().any(|r| r.finished) || !matching.iter().any(|r| !r.finished) {
        return Ok(());
    }
    let state_lines = states
        .iter()
        .map(|(name, invocation, record)| match record {
            Some(r) => format!(
                "{name}: {}, count {}, turn {}, receiver {}{}",
                if r.finished { "finished" } else { "unfinished" },
                r.progress.ran,
                r.current.as_ref().map_or("none", |t| t.id.as_str()),
                r.current_receiver
                    .as_ref()
                    .map_or("none", |t| t.attempt_id.as_str()),
                if r.invocation == *invocation {
                    ""
                } else {
                    " (different invocation)"
                }
            ),
            None => format!("{name}: no saved watch"),
        })
        .collect::<Vec<_>>()
        .join("; ");
    let prefix = format!(
        "{BIN} --root {} --as {}",
        mdkg_format::shell::hint_word(&root.to_string_lossy()),
        mdkg_format::shell::hint_word(actor)
    );
    let mut repair = vec![format!("Inspect: {prefix} agents status")];
    for record in matching.into_iter().filter(|r| !r.finished) {
        let resume = format!(
            "{prefix} agents resume {}",
            mdkg_format::shell::hint_word(&record.agent)
        );
        if record.current.is_some() || record.current_receiver.is_some() {
            repair.push(format!("{resume}; inspect the retained interruption metadata and Git/mail state before intentionally starting new work"));
        } else if a.once && !a.agents.is_empty() && record.progress.ran > 0 {
            repair.push(format!("{resume}; this retires the already charged manual pass; recovery is complete without another agents up for {}", record.agent));
        } else {
            repair.push(format!(
                "{resume}; then rerun only this unfinished agent with the same prompt: {}",
                recovery_up(&prefix, &record.agent, a)
            ));
        }
    }
    repair.push("Do not rerun finished agents as recovery. A later whole-group start or other changed selection/invocation is intentional new work.".into());
    Err(run_error(mdkg_session::RunError::failure("run.progress_invalid", format!(
        "selected invocation has mixed finished and unfinished watches; startup refused: {state_lines}"
    )).with_hint(repair.join("\n"))))
}

pub(super) struct Ready {
    pub(super) dir: PathBuf,
    pub(super) agents: Vec<Supervised>,
    pub(super) mails: Vec<crate::CliMail>,
    pub(super) progress: Vec<supervise::progress::Locked>,
    /// The committed definitions a long-running watch reloads on.
    pub(super) definitions: supervise::reload::Definitions,
    /// The coordinator store, whose versions it also watches.
    pub(super) store: Option<PathBuf>,
    /// How long it waited for a graph writer mid-commit, if it did.
    pub(super) sync_waited: Option<Duration>,
}

/// `coordination.agents.sync_lock_wait_s` when the config doesn't set it.
const DEFAULT_SYNC_LOCK_WAIT_S: u64 = 30;

/// How long a starting supervisor waits for a graph writer that's
/// mid-commit before refusing a frozen graph checkout:
/// `coordination.agents.sync_lock_wait_s`, whole seconds from 0 to 600.
fn sync_lock_wait(config: &Value) -> Result<Duration, GraphError> {
    match config.pointer("/coordination/agents/sync_lock_wait_s") {
        None => Ok(Duration::from_secs(DEFAULT_SYNC_LOCK_WAIT_S)),
        Some(v) => v
            .as_u64()
            .filter(|s| *s <= 600)
            .map(Duration::from_secs)
            .ok_or_else(|| {
                GraphError::failure(
                    Code::ConfigInvalid,
                    "coordination.agents.sync_lock_wait_s must be a whole number of seconds from 0 to 600",
                )
                .at(mdkg_graph::config::CONFIG_PATH, None)
            }),
    }
}

/// A sync wait the supervisor record couldn't keep: a warning, never the
/// exit code.
pub(super) fn warn_sync_record(show: &dyn Show, result: Result<(), mdkg_session::RunError>) {
    if let Err(e) = result {
        show.err(&format!(
            "warning: can't record the graph sync wait on the supervisor record: {}",
            terminal_safe(&e.message)
        ));
    }
}

fn saved_state(dir: &Path, name: &str) -> Result<Option<AgentState>, GraphError> {
    mdkg_session::state::load(dir, name).map_err(run_error)
}

/// A re-execed supervisor's `sync_failed`, under the id it inherited: its
/// record and the lifecycle stream show why it ended (`agents status`,
/// `agents events`). A first start has no id yet, and its error is the
/// command's own.
fn note_sync_failed(show: &dyn Show, top: &Path, bound: Duration, error: &GraphError) {
    let Some((id, _)) = supervise::registry::inherited() else {
        return;
    };
    let Ok(dir) = mdkg_session::state::run_dir(top) else {
        return;
    };
    warn_sync_record(
        show,
        supervise::registry::note_sync_failed(
            &dir,
            &id,
            bound.as_secs(),
            error.diagnostic.code.as_str(),
        ),
    );
    supervise::events::warn(supervise::events::record(
        &dir,
        &id,
        supervise::events::Kind::SyncFailed,
        supervise::events::Note {
            reason: Some(error.diagnostic.code.as_str()),
            ..supervise::events::Note::default()
        },
    ));
}

pub(super) fn ready(
    iface: &Interface<'_>,
    root: &Path,
    actor: Option<String>,
    a: &UpRequest,
    supervisor_id: &str,
) -> Result<Ready, GraphError> {
    let (host, show) = (iface.host, iface.show);
    let repo = (host.open)(root)?;
    let graph_ref = mdkg_api::agents::graph_ref(&repo.top)?;
    // The code base workers start from: optional in ref mode, the branch
    // work settles on in checkout mode (so its invocations hash as before).
    let main_ref = match &graph_ref {
        Some(graph) => graph.main_ref_base.clone(),
        None => Some(mdkg_api::leases::graph::git::main_ref(&repo.top)),
    };
    match &graph_ref {
        // Ref mode (R18): from any checkout, with no `.worktrees/graph` and
        // no main. Pending intents are replayed and the cache brought to
        // the tip, the catch-up every graph command makes; `agents up`
        // keeps the checkout as its root, so the binding ends here.
        Some(_) => {
            if !a.dry_run {
                (host.bind)(root)?;
                mdkg_api::leases::graph::unbind();
            }
        }
        // Checkout mode, unchanged: the graph checkout follows main.
        None => {
            let main = main_ref.as_deref().unwrap_or("main");
            let sync = mdkg_session::install::worktree::refresh_graph(&repo.top, main, a.dry_run);
            if let Some(note) = sync.note() {
                show.err(&terminal_safe(&note));
            }
            mdkg_graph::config::check_version(&repo.root)?;
        }
    }
    // One graph authority read (R1) builds the configuration and is what the
    // watch compares against, so a definition published while this loads
    // still reloads, and nothing changes between a check and the read. It's
    // committed objects only: an uncommitted edit never enters, in a first
    // start or a re-exec, and a re-exec names one. A wait for a graph
    // writer, below, reads it again, so the last read is the one used.
    let token = supervise::reload::ExecToken::inherited().filter(|_| !a.dry_run);
    let read = || -> Result<_, GraphError> {
        let authority = mdkg_session::orchestration::authority(&repo.root).map_err(run_error)?;
        if graph_ref.is_some() {
            // The committed config's version, as `bind` checks it.
            mdkg_graph::config::from_snapshot(authority.config.clone())?;
        }
        let snapshot = crate::agents::config_with(&repo.root, authority.clone())?;
        Ok((authority, snapshot))
    };
    let (mut authority, mut snapshot) = read()?;
    // A graph writer holding the graph-write lock, or mid-commit (Git's
    // index lock, staged files), is waited for, bounded, before a frozen
    // checkout is refused. Only a held lock or Git's index lock waits:
    // every other freeze was refused before the config was read.
    let sync_waited = match graph_ref {
        Some(_) => None,
        None if a.dry_run => {
            if let Some(warning) = mdkg_api::graph_repair::inspect_writable(
                &repo.root,
                (host.lease_inputs)(None).git_config_files.as_deref(),
            )? {
                show.err(&format!("warning: {}", terminal_safe(&warning)));
            }
            None
        }
        None => {
            let bound = sync_lock_wait(&snapshot.effective.values)?;
            match mdkg_api::graph_repair::wait_writable(
                &repo.root,
                (host.lease_inputs)(None).git_config_files.as_deref(),
                bound,
            ) {
                Ok(waited) => waited,
                Err(e) => {
                    if token.is_some() {
                        note_sync_failed(show, &repo.top, bound, &e);
                    }
                    return Err(e);
                }
            }
        }
    };
    // The writer it waited for may have committed new definitions or
    // config: what this supervisor runs is read again, after it.
    if sync_waited.is_some() {
        (authority, snapshot) = read()?;
    }
    for warning in &snapshot.warnings {
        show.err(&format!(
            "warning: {}",
            terminal_safe(&mdkg_api::redact::display_text(&warning.to_string()))
        ));
    }
    let cfg = &snapshot.effective.values;
    // Turn spans: the user config or the committed one, never the
    // machine-local layer a worker can write.
    let (telemetry, telemetry_warnings) =
        crate::turn::otlp::load(&repo.root, &authority.config).map_err(run_error)?;
    for warning in &telemetry_warnings {
        show.err(&format!("warning: {}", terminal_safe(warning)));
    }
    let graph = mdkg_api::agents::graph_id(&repo.root, &repo.top)?;
    let dir = mdkg_session::state::run_dir(&repo.top).map_err(run_error)?;
    let common = mdkg_git::common_dir(&repo.top)
        .map_err(|e| run_error(mdkg_session::RunError::io("can't find git common dir", e)))?;
    // The hosted agents bare `up` leaves out, named again if nothing is
    // left to run.
    let mut left_out = Vec::new();
    let mut names = if !a.agents.is_empty() {
        a.agents.clone()
    } else {
        // An agent whose harness its host launches (agy) isn't this
        // launcher's to run: named, it's refused (`run.unsupported`);
        // otherwise it's left out before the saved agents' fallback is
        // chosen, so it never stops the others or hides them, and each
        // one left out is noted.
        let (hosted, mut names): (Vec<String>, Vec<String>) = configured(cfg)
            .into_iter()
            .partition(|name| hosted_harness(cfg, name).is_some());
        if names.is_empty() {
            names = known(&dir);
            names.retain(|name| hosted_harness(cfg, name).is_none());
        }
        if !hosted.is_empty() {
            show.err(&format!(
                "note: left out {}: a hosted harness's agents are started by their host, not by this launcher",
                terminal_safe(&hosted.join(", "))
            ));
        }
        left_out = hosted;
        for name in receiver::route::actors(&common) {
            if receiver::mode(&repo.root, &dir, &name).map_err(run_error)?
                == receiver::Mode::Interactive
            {
                names.push(name);
            }
        }
        names.sort();
        names.dedup();
        names
    };
    // A re-exec leaves out the agents `agents stop` drained before it.
    if token.is_some()
        && let Some((_, stopped)) = supervise::registry::inherited()
    {
        names.retain(|n| !stopped.contains(n));
    }
    if names.is_empty() {
        // Definitions exist when hosted ones were left out: say so,
        // rather than that there are none.
        let message = if left_out.is_empty() {
            "no agents to run: no committed definitions or saved agents".to_string()
        } else {
            format!(
                "no agents to run: the committed definitions left out ({}) name a hosted harness, whose host starts them, and no other definition or saved agent is left to run here",
                left_out.join(", ")
            )
        };
        return Err(bad_agent("launcher", message));
    }
    // Lock acquisition and fingerprints use a stable order. Duplicate names
    // cannot silently share a budget, mail client, or lock.
    names.sort();
    check_selected(&names)?;
    let definitions = supervise::reload::Definitions::new(
        &repo.top,
        &repo.root,
        &repo.prefix,
        &names,
        &authority,
    );
    struct Plan {
        name: String,
        policy: Policy,
        headless: Option<(AgentArgs, crate::watch::WatchPlan)>,
        invocation: String,
    }
    let mut plans = Vec::new();
    let mut snapshots = Vec::new();
    for name in &names {
        mdkg_session::state::check_name(name).map_err(run_error)?;
        agent::check_execution(cfg, name).map_err(run_error)?;
        let mut policy = Policy::for_agent(cfg, name).map_err(run_error)?;
        policy.check_supported(name).map_err(run_error)?;
        if let Some(timeout) = a.timeout {
            policy.timeout = Some(Duration::from_secs(timeout));
        }
        if let Some(limit) = a.limit {
            policy.shape = crate::policy::Shape::Batch {
                max: limit as usize,
            };
        }
        let interactive = receiver::mode(&repo.root, &dir, name).map_err(run_error)?
            == receiver::Mode::Interactive;
        let entry = cfg.get("agents").and_then(|g| g.get(name));
        let headless = if interactive {
            check_interactive_flags(name, a)?;
            // A pass over a name nothing defines, saves, registers or
            // has sent mail to would only report it waiting: a typo, so
            // it fails (e2e B12). Mail waiting for it, supervisor
            // progress to recover, or a watch, still waits for the
            // registration. A store or progress folder that can't be
            // read counts as something waiting.
            if a.once
                && !configured(cfg).contains(name)
                && !known(&dir).contains(name)
                && !receiver::route::actors(&common).contains(name)
                && supervise::progress::actors(&dir).is_ok_and(|saved| !saved.contains(name))
                && if a.dry_run {
                    match mdkg_api::store::store_path(&repo.top)
                        .ok()
                        .and_then(|p| mdkg_api::store::Store::has_unacked_read_only(&p, name).ok())
                    {
                        Some(Some(has_unacked)) => !has_unacked,
                        // Absent store has zero unacked mail; dry-run must not create it.
                        Some(None) => true,
                        // Unreadable or needs upgrade: counts as something waiting.
                        None => false,
                    }
                } else {
                    repo.store_with_ttl((host.ttl_ms)())
                        .ok()
                        .inspect(|store| {
                            host.notify_upgrades(mdkg_api::store::upgrade_notices(store))
                        })
                        .and_then(|store| store.unacked(std::slice::from_ref(name)).ok())
                        .is_some_and(|unacked| unacked.is_empty())
                }
            {
                return Err(unknown_agent(name));
            }
            None
        } else {
            let new = saved_state(&dir, name)?.is_none();
            let mut args = crate::watch::run_args(name, entry, &a.pass(), new)?;
            if let Some(cwd) = &args.cwd
                && cwd.is_relative()
            {
                args.cwd = Some(repo.top.join(cwd));
            }
            let plan = crate::watch::plan_watch(&host, root, actor.clone(), &args, cfg)?;
            Some((args, plan))
        };
        let spec = headless.as_ref().map(|(_, p)| {
            let mut spec = p.agent.spec.clone();
            spec.pinned = None;
            spec
        });
        // Effective semantics, not argv, the running build, session, or Git
        // pins. Initial materialization must not change the restart identity.
        let value = serde_json::json!({
            "schema": "mdkg.watch-invocation.v1", "selected": names,
            "agent": name, "interactive": interactive, "spec": spec,
            "policy": policy, "instructions": crate::watch::instructions(name, entry)?,
            "root": repo.root, "launcher": (host.actor)(&repo, actor.clone()),
            "main_ref": main_ref,
            "once": a.once, "manual": a.once && !a.agents.is_empty(),
            "max_turns": a.max_turns, "wait": a.wait, "fresh": a.fresh,
            "prompt": a.prompt, "reply_kind": a.reply_kind,
            "keep_logs": a.keep_logs, "allow_zen": a.allow_zen,
            "binary_override": a.binary,
        });
        let invocation = mdkg_format::hash::Digest::of_record(&value)
            .map_err(|e| bad_agent(name, e))?
            .hex()
            .to_string();
        snapshots.push(if a.dry_run {
            None
        } else {
            mdkg_session::progress::inspect(&dir, graph, name).map_err(run_error)?
        });
        plans.push(Plan {
            name: name.clone(),
            policy,
            headless,
            invocation,
        });
    }
    // Re-execed after a reload: each agent's own unfinished watch continues
    // under the committed definitions read above (adopted under its lock
    // below). An uncommitted edit didn't enter them; it's only named.
    if token.is_some() {
        if let Some(path) = definitions.differs() {
            show.err(&format!(
                "warning: {} in this worktree differs from the graph authority's ({}); this restarted watch runs the authority's definitions",
                terminal_safe(&path),
                terminal_safe(definitions.source())
            ));
        } else if let Some(path) = definitions.dirty() {
            show.err(&format!(
                "warning: {} has uncommitted changes; this restarted watch runs the graph authority's definitions",
                terminal_safe(&path)
            ));
        }
    }
    let adopts = |name: &str, record: &mdkg_session::progress::Record| {
        !record.finished
            && token
                .as_ref()
                .and_then(|t| t.watch(name))
                .is_some_and(|w| w == record.watch_id)
    };
    for (p, record) in plans.iter().zip(&mut snapshots) {
        if let Some(record) = record
            && adopts(&p.name, record)
            && record.invocation != p.invocation
        {
            record.invocation = p.invocation.clone();
        }
    }
    let states: Vec<_> = plans
        .iter()
        .zip(&snapshots)
        .map(|(p, record)| (p.name.as_str(), p.invocation.as_str(), record.as_ref()))
        .collect();
    check_group_start(&states, &repo.root, &(host.actor)(&repo, actor.clone()), a)?;
    for (p, record) in plans.iter().zip(&snapshots) {
        if let Some(record) = record {
            check_invocation(record, &p.invocation)?;
        }
    }
    if plans.iter().any(|p| p.headless.is_none())
        && plans.iter().any(|p| p.policy.concurrency.is_some())
    {
        return Err(bad_agent(
            "launcher",
            "interactive queue receivers cannot enforce a model-turn concurrency cap; run them separately without that cap",
        ));
    }
    // Recheck every record under all locks before publishing any start or agent
    // state. Every worker keeps its lock until the entire invocation drains.
    let mut progress = Vec::new();
    if !a.dry_run {
        for p in &plans {
            let saved =
                supervise::progress::Locked::open(&dir, graph, &p.name).map_err(run_error)?;
            progress.push(saved);
        }
        for (p, saved) in plans.iter().zip(&mut progress) {
            if let Some(watch) = token.as_ref().and_then(|t| t.watch(&p.name))
                && saved.record().is_some_and(|r| adopts(&p.name, r))
            {
                saved.adopt(&p.invocation, watch).map_err(run_error)?;
                // Its worker decides once, at its start, whether to resume
                // the agent's work with no new mail (R1).
                if let Some(cause) = supervise::reload::Restart::inherited() {
                    saved.mark_restarted(cause);
                }
            }
        }
        let states: Vec<_> = plans
            .iter()
            .zip(&progress)
            .map(|(p, saved)| (p.name.as_str(), p.invocation.as_str(), saved.record()))
            .collect();
        check_group_start(&states, &repo.root, &(host.actor)(&repo, actor.clone()), a)?;
        for (p, saved) in plans.iter().zip(&progress) {
            if let Some(record) = saved.record() {
                check_invocation(record, &p.invocation)?;
            }
        }
        for (p, saved) in plans.iter().zip(&mut progress) {
            saved.start(&p.invocation, None).map_err(run_error)?;
        }
    }
    let mut agents = Vec::new();
    let mut mails = Vec::new();
    for (i, p) in plans.into_iter().enumerate() {
        let mut mail = if let Some((_, plan)) = &p.headless {
            plan.mail()
        } else {
            let mut mail = crate::CliMail::new(
                crate::program::this_binary(),
                repo.root.clone(),
                actor.clone().unwrap_or_else(|| p.name.clone()),
            );
            mail.trusted_common = Some(common.clone());
            mail.trusted_worktree = Some(repo.top.clone());
            mail
        };
        // Admission and every subsequent turn use this supervisor's holder
        // for the locked watch.
        if let Some(watch) = progress.get(i).and_then(|saved| saved.record()) {
            mail.holder =
                supervise::registry::turn_holder(&mail.launcher, supervisor_id, &watch.watch_id);
        }
        let mut opts = if let Some((args, plan)) = p.headless {
            let new = saved_state(&dir, &p.name)?.is_none();
            let mut opts = if a.dry_run || !new {
                crate::watch::apply_watch(plan, &args, false)?
            } else {
                receiver::with_mode(
                    &mut mail,
                    &repo.root,
                    &dir,
                    &p.name,
                    &repo.top,
                    |mode, _| {
                        if mode != receiver::Mode::Headless {
                            return Err(mdkg_session::RunError::failure(
                                "run.unknown_agent",
                                "actor became interactive; restart agents up",
                            ));
                        }
                        Ok(crate::watch::apply_watch(plan, &args, true))
                    },
                )
                .map_err(run_error)??
            };
            opts.definition_commit = supervise::reload::definition_commit(
                &repo.top,
                &repo.prefix,
                &p.name,
                &authority.commit,
            );
            opts.auth = p.policy.auth;
            opts.env = p.policy.env.clone();
            opts.limit = p.policy.batch_max();
            opts.digest_budget = match &p.policy.shape {
                crate::policy::Shape::Digest { budget } => Some(*budget),
                _ => None,
            };
            opts.timeout = p.policy.timeout.or(opts.timeout);
            opts.require_headless = true;
            // Ref mode: workers follow mainRef by notes before each turn;
            // `follow: "merge"` is 0.7.2's, and says so.
            if let Some(graph) = &graph_ref
                && let Some(main) = &graph.main_ref_base
            {
                let merge = cfg
                    .get("agents")
                    .and_then(|g| g.get(&p.name))
                    .and_then(|e| e.get("follow"))
                    .is_some_and(|f| f == "merge");
                opts.follow = Some(crate::turn::follow::Follow {
                    main_ref: main.clone(),
                    merge,
                });
            }
            opts
        } else {
            crate::TurnOptions {
                graph_root: Some(repo.root.clone()),
                common_dir: Some(common.clone()),
                trusted_worktree: Some(repo.top.clone()),
                launcher_root: Some(repo.top.clone()),
                mdkg: crate::watch::server_program(a.binary.as_deref())?,
                gate: crate::watch::gate_program()?,
                ..Default::default()
            }
        };
        opts.wake_kinds = agent::wake_kinds(cfg, &p.name).map_err(run_error)?;
        opts.fresh_per_task = p.policy.session == crate::policy::Session::FreshPerTask;
        mail.wake_kinds = opts.wake_kinds.clone();
        mail.wake_safety_poll = iface.wake_safety_poll;
        opts.telemetry = telemetry.clone();
        agents.push(Supervised {
            name: p.name,
            policy: p.policy,
            opts,
        });
        mails.push(mail);
    }
    Ok(Ready {
        dir,
        agents,
        mails,
        progress,
        definitions,
        store: mdkg_api::store::store_path(&repo.top).ok(),
        sync_waited,
    })
}

/// The selected agent names' own checks: each a valid name, none twice.
/// Pure, so `up` runs them before its first graph pull too.
fn check_selected(names: &[String]) -> Result<(), GraphError> {
    for name in names {
        mdkg_session::state::check_name(name).map_err(run_error)?;
    }
    let mut sorted: Vec<&String> = names.iter().collect();
    sorted.sort();
    if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(bad_agent("launcher", "duplicate selected agent"));
    }
    Ok(())
}

/// `up`'s checks of its arguments alone, which read nothing: the limit,
/// the flags only a manual pass takes, the git environment and the
/// selected names. The flag says whether a re-exec finishes its handoff
/// on the refusal.
pub(super) fn check_up_arguments(a: &UpRequest) -> Result<(), (GraphError, bool)> {
    if a.limit.is_some_and(|n| n < 1) {
        return Err((
            GraphError::usage(Code::UsageBadLimit, "--limit must be a positive integer"),
            false,
        ));
    }
    if (a.prompt.is_some() || a.dry_run || a.reply_kind.is_some())
        && (!a.once || a.agents.is_empty())
    {
        return Err((
            GraphError::usage(
                Code::UsageInvalidArguments,
                "--prompt, --dry-run and --reply-kind require agent names and --once",
            ),
            false,
        ));
    }
    crate::watch::no_inherited_git_env().map_err(|e| (e, false))?;
    // `ready`'s checks of the arguments alone, before the first pull below
    // can touch the network (DECISION 19 (T1)); it checks them again.
    check_selected(&a.agents).map_err(|e| (e, true))
}

/// The hosted harness agent `name`'s config entry names, if any.
fn hosted_harness(cfg: &Value, name: &str) -> Option<mdkg_session::HostedHarness> {
    let id = cfg.get("agents")?.get(name)?.get("harness")?.as_str()?;
    match mdkg_session::AgentHarness::parse(id)? {
        mdkg_session::AgentHarness::Hosted(h) => Some(h),
        mdkg_session::AgentHarness::Launched(_) => None,
    }
}
