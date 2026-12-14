//! `mdkg install`: the command's run, from its choice to its report, in
//! checkout mode and in ref mode, and its move to or from the graph ref.
//! It is the launcher operation `install.run` ([`install_op`]): the
//! interface binds the flags into an [`InstallRequest`], registers its
//! calls as a [`Host`] ([`crate::host::register`]) and prints the
//! [`InstallReport`] the call returns.

use std::path::{Path, PathBuf};

use mdkg_api::leases::repo::Repo;
use mdkg_api::setup;
use mdkg_api::skills::mirrors::professional_keeps;
use mdkg_api::{Call, GraphError, op};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_git as git;
use mdkg_ops::Report;
use mdkg_session::install::apply::lock_undo;
use mdkg_session::install::{Action, InstallReport, ignore, record};
use mdkg_session::{Harness, RunError, projection};

use super::DEFAULT_SERVER;
use super::held::{held_for_install, hold_turns, hold_unbound_install};
use super::ignores::{
    at_tip_has, created, git_stdout, ignore_hook_files, ignore_hook_files_first,
    preview_professional_ignores, projection_exclusions,
};
use crate::harness::Adapted as _;
use crate::host::Host;
use crate::watch::{no_inherited_git_env, server_program};

fn graph_error(e: RunError) -> GraphError {
    e.into_graph_error()
}

/// What `mdkg install` is asked to do: its flags, by their long names.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct InstallRequest {
    /// Show what would change and write nothing.
    pub dry_run: bool,
    /// Put back everything install changed here.
    pub undo: bool,
    /// The mdkg binary the MCP configs run (default: the interface's own).
    pub binary: Option<PathBuf>,
    /// Projections to add to the config's list, comma-separated.
    pub enable: Option<String>,
    /// Projections to take off the list, comma-separated.
    pub disable: Option<String>,
    /// Move this clone to the graph ref, or set its setup again.
    pub setup: Option<setup::Setup>,
    /// The professional setup's graph remote.
    pub graph_remote: Option<String>,
    /// Allow publishing design to the code base.
    pub publish_design: bool,
    /// Create or refresh the read-only graph view.
    pub view: bool,
    /// Install the hook projections the config lists.
    pub hooks: bool,
    /// Go back to checkout mode.
    pub checkout_mode: bool,
    /// The actor the MCP entries install writes start their server as:
    /// `MDKG_ACTOR` in each entry's environment.
    pub mcp_actor: Option<String>,
}

impl InstallRequest {
    /// No turn can run through an unsupported root folder. Rolling back
    /// that registration must remain possible without opening the store.
    pub fn unbound_rollback(&self, root: &Path) -> bool {
        self.checkout_mode && !self.undo && mdkg_api::config::root_folder_unsupported(root)
    }
}

/// The warning a finished install gives when the config it read has no
/// `projections` key; only a plain install writes the legacy default
/// (undo, the rollback to checkout mode and a changed list don't).
pub fn legacy_warning(root: &Path, choice: &InstallRequest) -> Option<Diagnostic> {
    (!choice.undo
        && !choice.checkout_mode
        && !lists_projections(choice.enable.as_deref())
        && !lists_projections(choice.disable.as_deref())
        && installed_config(root, choice).is_some_and(|c| mdkg_api::doctor::legacy_projections(&c)))
    .then(mdkg_api::doctor::legacy_projections_warning)
}

/// Whether this install moves the clone to or from the graph ref, or the
/// clone is in ref mode: then the checkout's config doesn't gate it.
pub fn installs_ref_mode(root: &Path, a: &InstallRequest) -> bool {
    let ref_mode = matches!(mdkg_graph::graphref::resolve(root), Ok(Some(_)));
    // An undo in a ref-mode clone needs no checkout `.mdkg` either.
    if a.undo {
        return ref_mode;
    }
    a.setup.is_some() || a.checkout_mode || ref_mode
}

/// `launcher.install`: [`install`] in the call's folder as its actor, with
/// the legacy-projection warning ([`legacy_warning`]) a finished plain
/// install gives on the same report. It runs the interface's registered
/// calls ([`crate::host::registered`]); an interface that registered none
/// is refused before anything is read.
pub(crate) fn install_op(call: &Call, req: &InstallRequest) -> Report<InstallReport> {
    let root = call.folder();
    let mut report = crate::host::registered("install")
        .and_then(|host| install(&host, root, call.actor().map(str::to_owned), req))
        .map_or_else(op::failed, Report::ok);
    if report.failure.is_none()
        && let Some(warning) = legacy_warning(root, req)
    {
        report.diagnostics.push(warning);
    }
    report
}

/// The graph writer's guard for a checkout-mode graph root, with the
/// interface's git config files.
fn lock_writer(
    host: &Host,
    root: &Path,
) -> Result<Option<mdkg_session::install::worktree::GraphWriteGuard>, GraphError> {
    let config_files = (host.lease_inputs)(None).git_config_files;
    mdkg_api::graph_repair::lock_writer(root, config_files.as_deref())
}

/// Runs `mdkg install` in the graph at `root` as `actor`.
pub fn install(
    host: &Host,
    root: &Path,
    actor: Option<String>,
    choice: &InstallRequest,
) -> Result<InstallReport, GraphError> {
    let InstallRequest {
        dry_run,
        undo,
        ref binary,
        ..
    } = *choice;
    let binary = binary.as_deref();
    let list = |s: Option<&str>| s.map_or(Ok(Vec::new()), projection::names);
    let enable = list(choice.enable.as_deref()).map_err(graph_error)?;
    let disable = list(choice.disable.as_deref()).map_err(graph_error)?;
    no_inherited_git_env()?;
    mdkg_api::doctor::require_git()?;
    // The server refuses the names no actor can be, so no entry names one.
    if let Some(actor) = &choice.mcp_actor {
        mdkg_api::actor::check_mailbox(actor)?;
        mdkg_api::actor::check_actor(actor)?;
    }
    // Direct callers bypass the CLI's checkout gate. Refuse before moving
    // stale records, binding the graph or marking the checkout for install.
    let unbound_rollback = !dry_run && choice.unbound_rollback(root);
    if !dry_run && !unbound_rollback {
        mdkg_api::store::preflight_upgrade(root)?;
    }
    if undo && installs_ref_mode(root, choice) {
        return ref_undo(host, root, actor, dry_run);
    }
    if installs_ref_mode(root, choice) {
        return ref_install(host, root, actor, choice, unbound_rollback);
    }
    let repo = (host.open)(root)?;
    // v0.1 installs only where the graph is the worktree's top: elsewhere
    // the configs, the skills and `mdkg mcp`'s own graph search
    // wouldn't line up.
    if !repo.prefix.is_empty() {
        return Err(GraphError::usage(
            Code::InstallUnsupportedLayout,
            format!(
                "the graph is in {} below the worktree's top; install needs it at the top",
                repo.prefix.trim_end_matches('/')
            ),
        ));
    }
    // Held from before install reads anything until it's done, released
    // however it ends.
    let _turns = if dry_run {
        None
    } else {
        Some(hold_turns(host, &repo, actor)?)
    };
    // What install changed is recorded in the launcher's folder, which no
    // agent can write, so `--undo` can put it back.
    let dir = install_undo_dir(&repo)?;
    if undo {
        let _graph_write = if dry_run {
            None
        } else {
            lock_writer(host, &repo.root)?
        };
        return crate::install::undo(&repo.top, &dir, dry_run).map_err(graph_error);
    }
    // The agents' MCP configs name this binary as `this_binary` does, or
    // `--binary` as given.
    let program = server_program(binary)?;
    let command = program.to_str().unwrap_or_default();
    let server = super::Server {
        command,
        actor: choice.mcp_actor.as_deref(),
        ..DEFAULT_SERVER
    };
    let aside = if dry_run {
        None
    } else {
        record::set_aside_stale(&repo.top, &dir).map_err(graph_error)?
    };
    // A dry run sets nothing aside: records a real run would set aside
    // aren't checked as this checkout's.
    if dry_run && record::records_stale(&repo.top, &dir) {
        // Nothing to check: they're an earlier checkout's.
    } else {
        record::check_records(&repo.top, &dir).map_err(graph_error)?;
    }
    // Repairs only for an install that holds the turns and writes.
    if !dry_run {
        record::repair_records(&repo.top, &dir).map_err(graph_error)?;
    }
    let graph =
        mdkg_session::install::worktree::GraphPlan::inspect(&repo.top, &git::main_ref(&repo.top))
            .map_err(graph_error)?;
    // Apply checks the undo lock and projection plan before graph setup can
    // create a checkout or ignore rule. A preview validates the same plan.
    let mut report = {
        let _held = lock_undo(Some(&dir), dry_run).map_err(graph_error)?;
        crate::install::install_changing_from(
            &repo.top,
            &repo.top,
            &server,
            &enable,
            &disable,
            Some(choice.hooks),
            true,
            Some(&dir),
        )
        .map_err(graph_error)?
    };
    // Check ignore refusals before graph creation can write a branch,
    // worktree registration or ignore line. Dry runs must refuse too.
    let listed = projection::Projections::read(&repo.top).map_err(graph_error)?;
    let (planned, _) = crate::install::opted_in(
        &repo.top,
        &repo.top,
        Some(&dir),
        &listed.with(&enable, &disable),
        choice.hooks,
        &enable,
    );
    // The refreshed list can restore a hook omitted by the old config.
    // Probe every hook (Git included), retaining existing opt-ins unless
    // this command explicitly disables them.
    let hooks: Vec<_> = projection::NAMES
        .iter()
        .copied()
        .filter(|name| name.starts_with("hooks:"))
        .collect();
    let (kept_hooks, _) = crate::install::opted_in(
        &repo.top,
        &repo.top,
        Some(&dir),
        &projection::Projections::of(&hooks).with(&[], &disable),
        choice.hooks,
        &enable,
    );
    let hook_targets: Vec<_> = crate::install::hook_targets(&kept_hooks)
        .into_iter()
        .chain(crate::install::personal_hook_targets(&kept_hooks))
        .collect();
    if !kept_hooks.names().is_empty()
        && graph
            .would_refresh_ignores(&hook_targets)
            .map_err(graph_error)?
    {
        return Err(GraphError::failure(
            Code::InstallUnmergeable,
            format!(
                "{} would fast-forward before install can check hooks against the updated ignore files",
                graph.path.display()
            ),
        )
        .with_hint(format!(
            "merge the configured main branch into {} to refresh it first, then run \
             install again; omitting --hooks does not disable previously installed hooks",
            graph.path.display()
        )));
    }
    ignore_hook_files_first(&repo.top, &planned, false, &dir, &|_| true, true)?;
    // The graph recheck must observe the checkout before this install edits
    // its tracked config. A setup failure must precede projection publication.
    let graph_note = graph.create(dry_run).map_err(graph_error)?;
    // GraphPlan owns its locks around setup/refresh; only acquire the writer
    // guard after those return, then retain it through projection publication.
    let _graph_write = if dry_run {
        None
    } else {
        lock_writer(host, &repo.root)?
    };
    // A graph refresh may have replaced the config checked by main.rs.
    mdkg_graph::config::check_version(&repo.root)?;
    if !dry_run {
        // The hook files to come are ignored before they're written.
        let listed = projection::Projections::read(&repo.top).map_err(graph_error)?;
        let (planned, _) = crate::install::opted_in(
            &repo.top,
            &repo.top,
            Some(&dir),
            &listed.with(&enable, &disable),
            choice.hooks,
            &enable,
        );
        let first = ignore_hook_files_first(&repo.top, &planned, false, &dir, &|_| true, false)?;
        report = crate::install::install_changing_from(
            &repo.top,
            &repo.top,
            &server,
            &enable,
            &disable,
            Some(choice.hooks),
            false,
            Some(&dir),
        )
        .map_err(graph_error)?;
        let listed = projection::Projections::read(&repo.top).map_err(graph_error)?;
        let (synced, _) = crate::install::opted_in(
            &repo.top,
            &repo.top,
            Some(&dir),
            &listed.with(&enable, &disable),
            choice.hooks,
            &enable,
        );
        let made = created(&report);
        report.notes.extend(ignore_hook_files(
            &repo.top, &synced, false, &dir, &made, &first,
        )?);
    }
    // Git merges node files with mdkg's driver, which keeps both sides'
    // appended sections; init registers it the same way.
    report.notes.extend(
        mdkg_session::install::merge_driver::register(&repo.root, command, dry_run)
            .map_err(graph_error)?,
    );
    report.notes.extend(aside);
    report.notes.push(graph_note);
    // Only a move that keeps the graph is offered: setup's own check,
    // for the local branch and each remote's.
    let keeps = git::toplevel(&repo.top).is_ok_and(|top| setup::can_offer_graph_move(&top));
    if keeps {
        report.notes.push(format!(
            "this clone is in checkout mode; `{BIN} install --setup local` (or `personal`, \
             `professional`) moves it to the graph ref"
        ));
    }
    Ok(report)
}

/// `install --undo` in a ref-mode clone: what install wrote in this
/// checkout goes back, from its record; the graph ref isn't touched, and
/// the checkout needs no `.mdkg`. Turns are held, as for install.
fn ref_undo(
    host: &Host,
    root: &Path,
    actor: Option<String>,
    dry_run: bool,
) -> Result<InstallReport, GraphError> {
    let top = git::toplevel(root).map_err(mdkg_api::store::git_error)?;
    let _turns = if dry_run {
        None
    } else {
        held_for_install(host, &top, actor)?
    };
    let mut report =
        crate::install::undo(&top, &undo_dir_of(&top)?, dry_run).map_err(graph_error)?;
    // The list is the graph's, shared with every checkout: left as it is,
    // and named. Read bounded (the binding's 1 MiB cap), each name as
    // written, so an unknown one is still named.
    let object = mdkg_graph::graphref::resolve(&top)
        .ok()
        .flatten()
        .map(|g| format!("{}:{}", g.name, mdkg_graph::config::CONFIG_PATH));
    let small = object.as_ref().is_some_and(|o| {
        git_stdout(&top, &["cat-file", "-s", o])
            .and_then(|s| s.trim().parse::<u64>().ok())
            .is_some_and(|n| n <= 1 << 20)
    });
    let listed: Option<Vec<String>> = object
        .filter(|_| small)
        .and_then(|o| git_stdout(&top, &["show", &o]))
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .map(|v| {
            v.get("projections")
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|n| n.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        });
    match listed {
        Some(names) if names.is_empty() => {}
        Some(names) => report.notes.push(format!(
            "the graph's projection list is left as it is ({}): it's shared on the graph ref; \
             `{BIN} install --disable <name>` takes one out",
            names.join(", ")
        )),
        None => report.notes.push(
            "the graph's projection list is left as it is: it's shared on the graph ref (it \
             couldn't be read here to name its entries)"
                .into(),
        ),
    }
    Ok(report)
}

/// Install in ref mode, or a move to or from it. Turns are held throughout,
/// as in checkout mode.
fn ref_install(
    host: &Host,
    root: &Path,
    actor: Option<String>,
    choice: &InstallRequest,
    unbound_rollback: bool,
) -> Result<InstallReport, GraphError> {
    projection_changes(choice)?;
    let top = git::toplevel(root).map_err(mdkg_api::store::git_error)?;
    // Before setup writes anything, after an earlier checkout's
    // record at this path is set aside.
    let undo = undo_dir_of(&top)?;
    // The rollback to checkout mode writes no projection and is the way
    // back, so an unusable record never blocks it: it's named and left in
    // place.
    let mut unusable = None;
    let aside = if choice.checkout_mode {
        if let Err(e) = record::check_records(&top, &undo) {
            // An earlier checkout's record at this path isn't broken: the
            // next projection install sets it aside.
            unusable = Some(if record::records_stale(&top, &undo) {
                format!(
                    "install's record in {} is an earlier checkout's at this path; it's left \
                     in place, and the next install here sets it aside and starts a new one",
                    undo.display()
                )
            } else {
                format!(
                    "warning: install's record in {} is unusable ({}); it's left in place, and \
                     install and undo refuse it until it's fixed or removed",
                    undo.display(),
                    e.message
                )
            });
        }
        None
    } else if choice.dry_run {
        None
    } else {
        record::set_aside_stale(&top, &undo).map_err(graph_error)?
    };
    // A dry run's records a real run would set aside aren't this
    // checkout's to check.
    let stale_preview = choice.dry_run && record::records_stale(&top, &undo);
    if !choice.checkout_mode && !stale_preview {
        record::check_records(&top, &undo).map_err(graph_error)?;
    }
    let _turns = if choice.dry_run || unbound_rollback {
        None
    } else {
        match held_for_install(host, &top, actor.clone()) {
            // The operator may have chosen a conventional ref without a
            // local branch or identity record. Its turns still share the
            // repository's coordinator.
            Err(e)
                if choice.setup.is_some()
                    && matches!(
                        e.diagnostic.code,
                        Code::GraphRefMissing | Code::GraphIdentityUnrecorded
                    )
                    && mdkg_graph::graphref::resolve(&top).is_ok_and(|g| {
                        g.is_some_and(|g| setup::is_default_or_legacy_graph_ref(&g.name))
                    }) =>
            {
                hold_unbound_install(host, &top, actor.clone())?
            }
            held => held?,
        }
    };
    let waits = if choice.checkout_mode {
        Vec::new()
    } else {
        refuse_open_changesets(host, &top, choice.dry_run)?
    };
    // The binding's shared graph lock would block the exclusive one setup
    // takes; the turns stay held. Bound again afterwards, for what reads
    // the graph next and for releasing the turns.
    mdkg_api::leases::graph::unbind();
    if choice.checkout_mode {
        let notes = setup::checkout_mode(&top, &git::main_ref(&top), choice.dry_run);
        if choice.dry_run {
            (host.bind_read_only)(&top).ok();
        } else if !unbound_rollback {
            (host.bind)(&top).ok();
        }
        let mut notes = notes?;
        notes.extend(unusable);
        if unbound_rollback {
            notes.push(
                "no turns were held: no command binds this clone's graph in its registered folder"
                    .to_owned(),
            );
        }
        return Ok(InstallReport {
            changes: Vec::new(),
            notes,
        });
    }
    let done = setup::setup(
        &top,
        &setup::Choice {
            setup: choice.setup,
            graph_remote: choice.graph_remote.as_deref(),
            publish_design: choice.publish_design,
            view: choice.view,
            dry_run: choice.dry_run,
            shape_limit: setup::entry_limit(&(host.caller_env)()),
        },
        |source, non_regular, listed, setup| {
            preview_setup_projections(source, non_regular, &top, listed, setup, choice, &undo)
        },
    );
    if choice.dry_run {
        (host.bind_read_only)(&top).ok();
    } else {
        (host.bind)(&top).ok();
    }
    let done = done?;
    // Setup previews deliberately return graph=false because they did
    // not create or adopt a ref. An already configured, readable graph
    // can still preview its projection changes without a publication.
    let preview_graph = choice.dry_run
        && mdkg_graph::graphref::resolve(&top)
            .map_err(|e| mdkg_api::leases::graph::graph_error(e.code, e.message))?
            .is_some_and(|graph| {
                git_stdout(
                    &top,
                    &[
                        "rev-parse",
                        "--verify",
                        &format!("{}^{{commit}}", graph.name),
                    ],
                )
                .is_some()
            });
    let mut report = if done.graph || preview_graph {
        projections(host, &top, actor, choice, done.setup)?
    } else {
        InstallReport {
            changes: Vec::new(),
            notes: Vec::new(),
        }
    };
    let mut notes: Vec<String> = aside.into_iter().collect();
    notes.extend(waits);
    notes.extend(done.notes);
    notes.append(&mut report.notes);
    report.notes = notes;
    Ok(report)
}

/// Parse and reject conflicting flags before setup can change state.
fn projection_changes(
    choice: &InstallRequest,
) -> Result<(Vec<&'static str>, Vec<&'static str>), GraphError> {
    let list = |s: Option<&str>| s.map_or(Ok(Vec::new()), projection::names);
    let enable = list(choice.enable.as_deref()).map_err(graph_error)?;
    let disable = list(choice.disable.as_deref()).map_err(graph_error)?;
    if let Some(both) = enable.iter().find(|n| disable.contains(n)) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("{both} is both enabled and disabled"),
        ));
    }
    Ok((enable, disable))
}

/// Preflight the selected committed source before setup publishes it.
fn preview_setup_projections(
    source: &Path,
    non_regular: &[PathBuf],
    top: &Path,
    listed: &projection::Projections,
    setup: setup::Setup,
    choice: &InstallRequest,
    undo: &Path,
) -> Result<(), GraphError> {
    let (enable, disable) = projection_changes(choice)?;
    let next = listed.with(&enable, &disable);
    let (mut requested, _) =
        crate::install::opted_in(source, top, Some(undo), &next, choice.hooks, &enable);
    super::hook_files::defer_git_repair(top, &mut requested, choice.hooks, &enable, &disable);
    let professional = setup == setup::Setup::Professional;
    let mut removing = disable;
    if professional {
        for h in Harness::ALL {
            let layout = h.adapter().hook_layout();
            let name = projection::name(&format!("hooks:{}", h.name())).map_err(graph_error)?;
            if layout.personal
                && std::fs::symlink_metadata(top.join(layout.target))
                    .is_ok_and(|m| m.file_type().is_symlink())
            {
                requested = requested.with(&[], &[name]);
                removing.retain(|n| *n != name);
            }
        }
        if !enable.contains(&projection::AGENTS_MD) {
            requested = requested.with(&[], &[projection::AGENTS_MD]);
        }
    }
    let program = server_program(choice.binary.as_deref())?;
    let server = super::Server {
        command: program.to_str().unwrap_or_default(),
        actor: choice.mcp_actor.as_deref(),
        ..DEFAULT_SERVER
    };
    for h in Harness::ALL.into_iter().filter(|h| requested.hooks(*h)) {
        let canonical = Path::new(h.adapter().hook_layout().canonical);
        if let Some(entry) = non_regular
            .iter()
            .find(|entry| canonical.starts_with(entry))
        {
            return Err(GraphError::failure(
                Code::InstallUnmergeable,
                format!(
                    "{} cannot be projected: committed source {} is a symlink or gitlink, not a missing default",
                    canonical.display(),
                    entry.display()
                ),
            ));
        }
    }
    // missing_canonical also reuses opencode_plugin_upgrade for an exact
    // previous default, matching the canonical bytes projections publishes.
    let pending: Vec<_> = Harness::ALL
        .into_iter()
        .filter(|h| requested.hooks(*h))
        .filter_map(|h| {
            crate::install::hook_files::missing_canonical(source, server.command, h)
                .map(|(_, text)| (h, text))
        })
        .collect();
    let keep = |path: &Path| !professional || professional_keeps(top, path);
    let plan = crate::install::preview_listed_with_hooks(
        source,
        top,
        &server,
        &requested,
        &removing,
        &keep,
        &pending,
        Some(undo),
    )
    .map_err(graph_error)?;
    ignore_hook_files_first(top, &requested, professional, undo, &keep, true)?;
    if professional {
        preview_professional_ignores(top, &plan, &requested)?;
    }
    Ok(())
}

/// Ref mode's projections: the list the graph tip's config holds, read with
/// the skills and the hooks' canonical files from the graph cache, and
/// written into the checkout. `--enable` and `--disable`, and a canonical
/// hook file the graph lacks, are published to the graph ref first, in one
/// compare-and-swap. The professional setup writes only files the
/// repository doesn't track, each added to the common `info/exclude`, and
/// the AGENTS.md block only when this install enables it.
fn projections(
    host: &Host,
    top: &Path,
    actor: Option<String>,
    choice: &InstallRequest,
    setup: setup::Setup,
) -> Result<InstallReport, GraphError> {
    use mdkg_graph::refwrite::{Change, LockMode, Request};
    let (enable, disable) = projection_changes(choice)?;
    let program = server_program(choice.binary.as_deref())?;
    let command = program.to_str().unwrap_or_default();
    let server = super::Server {
        command,
        actor: choice.mcp_actor.as_deref(),
        ..DEFAULT_SERVER
    };
    let bound = |e: Option<PathBuf>| {
        e.ok_or_else(|| {
            GraphError::failure(
                Code::GraphRefMissing,
                "the graph ref isn't readable after setup",
            )
        })
    };
    let cache = bound(if choice.dry_run {
        (host.bind_read_only)(top)?
    } else {
        (host.bind)(top)?
    })?;
    let repo = (host.open)(&cache)?;
    let undo = install_undo_dir(&repo)?;
    if !(choice.dry_run && record::records_stale(top, &undo)) {
        record::check_records(top, &undo).map_err(graph_error)?;
    }
    // The turns are held here: repairs only for an install that writes.
    if !choice.dry_run {
        record::repair_records(top, &undo).map_err(graph_error)?;
    }
    // What the publish changes is read at one tip, which is its base: a
    // change published meanwhile is refused as stale, never overwritten.
    let graph = mdkg_graph::graphref::resolve(top)
        .map_err(|e| mdkg_api::leases::graph::graph_error(e.code, e.message))?
        .ok_or_else(|| GraphError::failure(Code::GraphRefMissing, "the graph ref isn't set"))?;
    let read_at = git_stdout(
        top,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}", graph.name),
        ],
    )
    .map(|s| s.trim().to_owned())
    .ok_or_else(|| GraphError::failure(Code::GraphRefMissing, "the graph ref has no commit"))?;
    let at_tip = |path: &str| git_stdout(top, &["show", &format!("{read_at}:{path}")]);
    let text = at_tip(mdkg_graph::config::CONFIG_PATH).ok_or_else(|| {
        GraphError::failure(
            Code::ConfigUnreadable,
            "can't read the graph's config at its tip",
        )
    })?;
    let parsed: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        GraphError::failure(Code::ConfigInvalid, format!("the graph's config: {e}"))
    })?;
    let listed = projection::Projections::from_config(&parsed).map_err(graph_error)?;
    let next = listed.with(&enable, &disable);
    // Hooks are opt-in: only those asked for, or installed here.
    let (mut opted, skipped) =
        crate::install::opted_in(&cache, top, Some(&undo), &next, choice.hooks, &enable);
    // The professional setup leaves a link alone, and a per-user hook file
    // is never written through one: that hook projection is left out
    // rather than failing the install. Disabling it leaves the link alone
    // too: the list change is published, and nothing is removed through the
    // link.
    let mut linked = Vec::new();
    // The disables asked for are published as asked; only the local
    // removal leaves a linked target alone.
    let mut removing = disable.clone();
    if setup == setup::Setup::Professional {
        for h in Harness::ALL {
            let l = h.adapter().hook_layout();
            let name = projection::name(&format!("hooks:{}", h.name())).map_err(graph_error)?;
            if l.personal
                && (opted.hooks(h) || disable.contains(&name))
                && std::fs::symlink_metadata(top.join(l.target))
                    .is_ok_and(|m| m.file_type().is_symlink())
            {
                opted = opted.with(&[], &[name]);
                removing.retain(|d| *d != name);
                linked.push(l.target);
            }
        }
    }
    let mut changes = Vec::new();
    // A changed list is published; so is an unchanged one that the config
    // doesn't list yet, as checkout mode writes it, so `install --enable`
    // records the legacy default.
    if (!enable.is_empty() || !disable.is_empty())
        && (next.names() != listed.names() || !listed.declared())
    {
        let new = projection::set_in_config(&text, &next.names()).ok_or_else(|| {
            GraphError::failure(Code::ConfigInvalid, ".mdkg/config.json isn't a JSON object")
        })?;
        changes.push(Change::Put {
            path: mdkg_graph::config::CONFIG_PATH.into(),
            bytes: new.into_bytes(),
        });
    }
    for h in Harness::ALL {
        if opted.hooks(h)
            && let Some((path, text)) =
                crate::install::hook_files::missing_canonical(&cache, command, h)
            && (!at_tip_has(top, &read_at, &path)?
                || (h == Harness::OpenCode
                    && at_tip(&path)
                        .and_then(|old| crate::hooks::opencode_plugin_upgrade(&old))
                        .as_deref()
                        == Some(text.as_str())))
        {
            changes.push(Change::Put {
                path,
                bytes: text.into_bytes(),
            });
        }
    }
    // The professional setup leaves AGENTS.md alone unless asked now.
    let mut synced = opted;
    if setup == setup::Setup::Professional && !enable.contains(&projection::AGENTS_MD) {
        synced = synced.with(&[], &[projection::AGENTS_MD]);
    }
    let mut notes = Vec::new();
    notes.extend(super::hook_files::defer_git_repair(
        top,
        &mut synced,
        choice.hooks,
        &enable,
        &disable,
    ));
    if !skipped.is_empty() {
        notes.push(crate::install::skipped_note(&skipped));
    }
    if !linked.is_empty() {
        notes.push(format!(
            "left alone, since they're links: {}; install never writes a per-user hook file \
             through one",
            linked.join(", ")
        ));
    }
    let professional = setup == setup::Setup::Professional;
    // A file whose tracking can't be read counts as tracked: left alone.
    // Each path's answer is read once, so the plan the exclusions come
    // from and the write that follows it leave the same files alone.
    let answers = std::cell::RefCell::new(std::collections::HashMap::new());
    let keep = |path: &Path| {
        !professional
            || *answers
                .borrow_mut()
                .entry(path.to_path_buf())
                .or_insert_with(|| professional_keeps(top, path))
    };
    let sync = |dry_run: bool| {
        crate::install::install_listed(
            &cache,
            top,
            &server,
            &synced,
            &removing,
            &keep,
            dry_run,
            Some(&undo),
        )
        .map_err(graph_error)
    };
    let common = git::common_dir(top)
        .and_then(std::fs::canonicalize)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
    let exclude_file = common.join("info").join("exclude");
    // A per-user hook file install found keeps its ignore state.
    let personal = crate::install::personal_hook_targets(&synced);
    let writes = |report: &InstallReport| projection_exclusions(report, &synced);
    // Preview the entire future sync with the canonical hook bytes this
    // publication will add. Parsing, keep() filtering, and shared landing
    // checks must be the same as the eventual sync, in every setup.
    let pending_hooks: Vec<(Harness, String)> = Harness::ALL
        .into_iter()
        .filter_map(|h| {
            changes.iter().find_map(|change| match change {
                Change::Put { path, bytes } if path == h.adapter().hook_layout().canonical => {
                    Some(String::from_utf8(bytes.clone()).map(|text| (h, text)))
                }
                _ => None,
            })
        })
        .collect::<Result<_, _>>()
        .map_err(|e| GraphError::failure(Code::InstallUnmergeable, e.to_string()))?;
    let plan = crate::install::preview_listed_with_hooks(
        &cache,
        top,
        &server,
        &synced,
        &removing,
        &keep,
        &pending_hooks,
        Some(&undo),
    )
    .map_err(graph_error)?;
    // The same read-only checks ran before setup's ref/config writes.
    // Dry runs must refuse too, without adding any real ignore lines.
    if professional {
        preview_professional_ignores(top, &plan, &synced)?;
    }
    // Real installs ignore hook files before writing them. Previews
    // validate the same patterns without publishing those lines.
    let first = ignore_hook_files_first(top, &synced, professional, &undo, &keep, choice.dry_run)?;
    if !changes.is_empty() {
        let paths: Vec<&str> = changes.iter().map(Change::path).collect();
        if choice.dry_run {
            notes.push(format!(
                "dry run: would publish {} to the graph ref",
                paths.join(", ")
            ));
        } else {
            let who = (host.actor)(&repo, actor);
            let store = repo.store_with_ttl((host.ttl_ms)())?;
            host.notify_upgrades(mdkg_api::store::upgrade_notices(&store));
            let clone = store.store_id().map_err(mdkg_api::store::store_error)?;
            drop(store);
            notes.push(format!("published {} to the graph ref", paths.join(", ")));
            // A hook disabled in the list is marked off here before it's
            // published, so an interruption before the sync never leaves
            // its old hook looking opted in: every disable asked for, a
            // linked one left alone included, and while still bound, so a
            // failure here leaves the turns releasable.
            crate::install::mark_hooks_off(top, &undo, &disable).map_err(graph_error)?;
            drop(repo);
            // The writer takes the exclusive graph lock; the binding's
            // shared one would block it.
            mdkg_api::leases::graph::unbind();
            let published = (|| {
                let writer = graph
                    .writer(top, LockMode::Local)
                    .map_err(|e| mdkg_api::leases::graph::graph_error(e.code, e.message))?;
                let to = |e: mdkg_graph::refwrite::Error| {
                    mdkg_api::leases::graph::graph_error(e.code(), e.to_string())
                };
                writer
                    .write(&Request {
                        id: format!("install-{}", uuid::Uuid::now_v7()),
                        base: Some(writer.snapshot_at(&read_at).map_err(to)?),
                        changes,
                        message: "install projections".into(),
                        trailers: vec![("Mdkg-Actor".into(), who), ("Mdkg-Clone".into(), clone)],
                    })
                    .map_err(to)
            })();
            let rebound = (host.bind)(top);
            let tip = published?.commit;
            if bound(rebound?)? != cache {
                return Err(GraphError::failure(
                    Code::GraphRefMissing,
                    "the graph cache moved during install",
                ));
            }
            // The publish checks only the paths it changes: a projection
            // list changed meanwhile, elsewhere, would sync a list the
            // graph no longer holds.
            let now = git_stdout(
                top,
                &[
                    "show",
                    &format!("{tip}:{}", mdkg_graph::config::CONFIG_PATH),
                ],
            )
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| projection::Projections::from_config(&v).ok());
            if now.as_ref().map(|p| p.names()) != Some(next.names()) {
                return Err(GraphError::conflict(
                    Code::GraphWriteStale,
                    "the graph's projection list changed while install published to it",
                )
                .with_hint("run install again: it reads the list at the graph's new tip"));
            }
        }
    }
    let mut report = if choice.dry_run {
        plan
    } else if professional {
        let planned = {
            let _held = lock_undo(Some(&undo), false).map_err(graph_error)?;
            writes(&sync(true)?)
        };
        let before: Vec<(String, Option<Vec<u8>>)> = planned
            .iter()
            .map(|(p, l)| (l.clone(), std::fs::read(top.join(p)).ok()))
            .collect();
        let lines: Vec<String> = planned.iter().map(|(_, l)| l.clone()).collect();
        let added =
            ignore::exclude_lines(top, &exclude_file, &lines, Some(&undo)).map_err(graph_error)?;
        match sync(false) {
            Ok(r) => r,
            Err(e) => {
                let untouched: Vec<String> = before
                    .into_iter()
                    .zip(&planned)
                    .filter(|((l, was), (p, _))| {
                        added.contains(l) && std::fs::read(top.join(p)).ok() == *was
                    })
                    .map(|((l, _), _)| l)
                    .collect();
                ignore::unexclude_lines(top, &exclude_file, &untouched, Some(&undo)).ok();
                return Err(e);
            }
        }
    } else {
        sync(false)?
    };
    if !choice.dry_run {
        notes.extend(ignore_hook_files(
            top,
            &synced,
            professional,
            &undo,
            &created(&report),
            &first,
        )?);
    }
    if professional && !choice.dry_run {
        // Anything the plan didn't foresee (it changed between the two).
        let lines: Vec<String> = writes(&report).into_iter().map(|(_, l)| l).collect();
        ignore::exclude_lines(top, &exclude_file, &lines, Some(&undo)).map_err(graph_error)?;
        // A per-user file install found keeps its ignore state.
        let found: Vec<&str> = report
            .changes
            .iter()
            .filter(|c| c.action == Action::Updated && personal.contains(&c.path.as_str()))
            .map(|c| c.path.as_str())
            .collect();
        if !found.is_empty() {
            notes.push(format!(
                "each file install wrote is in the common info/exclude, except {}, which it \
                 found there and leaves as git ignored it or not",
                found.join(", ")
            ));
        } else if report.changes.iter().any(|c| c.action != Action::Removed) {
            notes.push("each file install wrote is in the common info/exclude".into());
        }
    }
    notes.append(&mut report.notes);
    report.notes = notes;
    Ok(report)
}

/// The move from checkout mode to the graph ref, with changesets still
/// open, is refused rather than drained in 0.7.1: once the clone follows
/// the graph ref, a branch merged into main no longer settles them. A clone
/// already in ref mode, or one with no graph yet, has none to lose.
fn refuse_open_changesets(
    host: &Host,
    top: &Path,
    dry_run: bool,
) -> Result<Vec<String>, GraphError> {
    // Whatever this checkout holds: the store is the clone's, and a
    // checkout from before the graph still moves the clone.
    if !matches!(mdkg_graph::graphref::resolve(top), Ok(None)) {
        return Ok(Vec::new());
    }
    let path = mdkg_api::leases::graph::git::store_path(top)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(GraphError::failure(Code::IoReadFailed, e.to_string())),
        Ok(_) => {}
    }
    // A dry run writes nothing: opening the store may upgrade it, and
    // observing journals settlement.
    if dry_run {
        return Ok(vec![format!(
            "dry run: the coordinator isn't read; the move is refused while changesets are open \
             (`{BIN} status` lists them)"
        )]);
    }
    // Opened as Repo::store() opens it.
    let mut store = mdkg_api::store::open_for(top, (host.ttl_ms)())?;
    host.notify_upgrades(mdkg_api::store::upgrade_notices(&store));
    // Settled ones (main holds them now) aren't open: main is read under
    // each graph-owned path, nested workspaces too, so content merged by
    // squash or rebase settles. With no main nothing settles them, and the
    // queue stands as recorded.
    let main = git::main_ref(top);
    if git::has_ref(top, &main) {
        let paths = setup::committed_graph_paths(top, &main)?
            .unwrap_or_else(|| vec![mdkg_graph::committed::DEFAULT_DIR.to_owned()]);
        for prefix in paths {
            store
                .observe_main(top, &main, &prefix)
                .map_err(mdkg_api::store::store_error)?;
        }
    }
    let state = store.coordinator().map_err(mdkg_api::store::store_error)?;
    let open: Vec<String> = state
        .settlement_queue()
        .iter()
        .map(|c| c.id.to_string())
        .collect();
    if open.is_empty() {
        return Ok(Vec::new());
    }
    Err(mdkg_api::leases::graph::graph_error(
        "graph.open_changesets",
        format!(
            "{} open changeset(s) ({}) settle only on main; moving to the graph ref now would \
             leave them behind",
            open.len(),
            open.join(", ")
        ),
    )
    .with_hint(format!(
        "merge or abandon them first (`{BIN} status` lists them; `{BIN} abandon --branch \
         <branch>` drops one), then run install again"
    )))
}

/// Where install keeps its undo record for this worktree:
/// `<common>/mdkg/install/<id>`.
fn install_undo_dir(repo: &Repo) -> Result<PathBuf, GraphError> {
    undo_dir_of(&repo.top)
}

/// [`install_undo_dir`] for the checkout `top`.
fn undo_dir_of(top: &Path) -> Result<PathBuf, GraphError> {
    let common = git::common_dir(top)
        .and_then(std::fs::canonicalize)
        .map_err(|e| {
            graph_error(RunError::failure(
                "io.read_failed",
                format!("can't find this repository's git folder: {e}"),
            ))
        })?;
    Ok(record::undo_dir(&common.join("mdkg").join("install"), top))
}

/// Whether `--enable` or `--disable` names a projection: only then does
/// install write the key (`--enable ""` writes none).
fn lists_projections(list: Option<&str>) -> bool {
    list.is_some_and(|l| projection::names(l).is_ok_and(|n| !n.is_empty()))
}

/// The config a finished install read: the graph ref's tip in ref mode,
/// the checkout's otherwise. `None` when it can't be read.
fn installed_config(root: &Path, choice: &InstallRequest) -> Option<serde_json::Value> {
    let text = if installs_ref_mode(root, choice) {
        let top = git::toplevel(root).ok()?;
        let graph = mdkg_graph::graphref::resolve(&top).ok()??;
        git_stdout(
            &top,
            &[
                "show",
                &format!("{}:{}", graph.name, mdkg_graph::config::CONFIG_PATH),
            ],
        )?
    } else {
        std::fs::read_to_string(root.join(mdkg_graph::config::CONFIG_PATH)).ok()?
    };
    serde_json::from_str(&text).ok()
}
