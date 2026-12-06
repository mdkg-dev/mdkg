//! Crash-replay validation and resumption for `migrating-ref.json` (`F6`, `F7`,
//! `F9`, `F10`, `F11`, `N1`).

use std::path::Path;

use mdkg_format::Diagnostic;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;
use mdkg_graph::graphref::migrate::{MIGRATING_FILE, MigrationJournal};

use crate::leases::graph::graph_error;

#[cfg(test)]
use super::CrashAfter;
use super::checks::{
    CommonConfig, check_other_worktrees, check_quiescent, normalize_graph_ref, normalize_main_ref,
    plan_remote, validate_target_ref_available, validate_target_ref_policy,
};
use super::{
    ConfigChange, MigrateRefData, MigrateRefRequest, execute_steps, protected_branches,
    read_symbolic_head, validated_admin_dir,
};

pub(super) fn replay_journal(
    top: &Path,
    common: &Path,
    registered: Option<&Path>,
    journal: MigrationJournal,
    req: &MigrateRefRequest,
    now_ms: u64,
    #[cfg(test)] crash_after: Option<CrashAfter>,
) -> Result<(MigrateRefData, Vec<Diagnostic>), GraphError> {
    if let Some(ref requested_to) = req.to
        && requested_to != &journal.to
    {
        return Err(graph_error(
            "graph.migrating_ref",
            format!(
                "an interrupted migration to {} is in progress; finish it without changing --to (got {requested_to})",
                journal.to
            ),
        ));
    }

    // Fail closed if either ref moved to a different OID than journal.oid (N1).
    let from_oid = mdkg_git::refs::ref_direct_oid(common, &journal.from).map_err(|e| {
        graph_error(
            "graph.migrating_ref",
            format!("cannot read source ref {} during replay: {e}", journal.from),
        )
    })?;
    let to_oid = mdkg_git::refs::ref_direct_oid(common, &journal.to).map_err(|e| {
        graph_error(
            "graph.migrating_ref",
            format!("cannot read target ref {} during replay: {e}", journal.to),
        )
    })?;
    if let Some(ref actual) = from_oid
        && actual != &journal.oid
    {
        return Err(graph_error(
            "graph.migrating_ref",
            format!(
                "cannot replay migration: source ref {} moved to {actual} (journal expects {})",
                journal.from, journal.oid
            ),
        )
        .with_hint(divergence_recovery_hint(&journal)));
    }
    if let Some(ref actual) = to_oid
        && actual != &journal.oid
    {
        return Err(graph_error(
            "graph.migrating_ref",
            format!(
                "cannot replay migration: target ref {} moved to {actual} (journal expects {})",
                journal.to, journal.oid
            ),
        )
        .with_hint(divergence_recovery_hint(&journal)));
    }
    if from_oid.is_none() && to_oid.is_none() {
        return Err(graph_error(
            "graph.migrating_ref",
            format!(
                "cannot replay migration: neither {} nor {} exists at {}",
                journal.from, journal.to, journal.oid
            ),
        )
        .with_hint(divergence_recovery_hint(&journal)));
    }

    // Verify every recorded config key matches either its expected old or new value.
    let cfg = CommonConfig::read(top, common)?;
    for entry in &journal.config {
        let current = cfg.single(&entry.key)?;
        let matches_old = current == entry.old;
        let matches_new = current.as_deref() == Some(entry.new.as_str());
        if !matches_old && !matches_new {
            return Err(graph_error(
                "graph.migrating_ref",
                format!(
                    "cannot replay migration: config key {} diverged to {:?} (expected {:?} or {:?})",
                    entry.key, current, entry.old, entry.new
                ),
            ));
        }
    }

    // Verify worktree HEAD if recorded (and refuse reftable backend cleanly, F11).
    if let (Some(admin), Some(old_head)) = (&journal.worktree_admin, &journal.symbolic_head) {
        let git_dir = validated_admin_dir(common, admin)?;
        if mdkg_git::refs::is_reftable_git_dir(&git_dir) {
            return Err(graph_error(
                "graph.unsupported",
                "migrating a registered graph checkout HEAD on a reftable repository is not supported",
            ));
        }
        let head = read_symbolic_head(&git_dir)?;
        if head != *old_head && head != journal.to {
            return Err(graph_error(
                "graph.migrating_ref",
                format!(
                    "cannot replay migration: worktree {admin} HEAD is {head:?} (expected {old_head:?} or {:?})",
                    journal.to
                ),
            ));
        }
    }

    // Reapply live preconditions under both locks during replay (F6).
    let main_ref = cfg
        .single("mdkg.mainref")?
        .map(|raw| normalize_main_ref(top, &raw))
        .transpose()?;
    let protected = protected_branches(top, common, Some(&journal.oid), main_ref.as_deref());
    validate_target_ref_policy(&journal.to, main_ref.as_deref(), &protected)?;
    if to_oid.is_none() {
        validate_target_ref_available(top, common, &journal.to)?;
    }
    check_other_worktrees(top, common, &journal.from, &journal.to, registered)?;
    let warnings = check_quiescent(common, &cfg, now_ms, req.dry_run)?;
    verify_replay_identity(top, &journal, &cfg)?;

    let (_, remote_steps) = plan_remote(
        common,
        &cfg,
        &journal.from,
        &journal.to,
        main_ref.as_deref(),
        &protected,
    )?;

    if req.dry_run {
        return Ok((
            MigrateRefData {
                mode: journal.mode,
                from: journal.from,
                to: journal.to,
                oid: journal.oid,
                dry_run: true,
                migrated: false,
                already_migrated: false,
                replayed: true,
                config_changes: journal.config.iter().map(ConfigChange::from).collect(),
                worktree_admin: journal.worktree_admin,
                pinned_remote_ref: journal.pin_remote_ref,
                remote_steps,
            },
            warnings,
        ));
    }

    let data = execute_steps(
        common,
        &journal,
        remote_steps,
        true,
        #[cfg(test)]
        crash_after,
    )?;
    Ok((data, warnings))
}

pub(super) fn divergence_recovery_hint(journal: &MigrationJournal) -> String {
    let short_oid = &journal.oid[..journal.oid.len().min(12)];
    let from = mdkg_format::shell::hint_word(&journal.from);
    let to = mdkg_format::shell::hint_word(&journal.to);
    format!(
        "inspect both refs with `git rev-parse {from} {to}` and `git log --oneline -n 5 {from} {to}`; \
         decide which commit is the intended graph tip, then either reset the diverged ref back \
         to {short_oid} and rerun `{BIN} graph migrate-ref`, or reconcile refs and `mdkg.graph.*` \
         local Git config manually before removing `<common>/mdkg/graph/{MIGRATING_FILE}`",
    )
}

fn verify_replay_identity(
    top: &Path,
    journal: &MigrationJournal,
    cfg: &CommonConfig,
) -> Result<(), GraphError> {
    let authority = mdkg_graph::graphref::authority_at(top, &journal.oid)
        .map_err(|e| graph_error(e.code, e.message))?;
    if journal.mode == "ref" {
        let id_refs = cfg.graph_id_refs()?;
        let matched = id_refs.iter().any(|(id, raw)| {
            id == &authority.graph_id
                && normalize_graph_ref(raw, "mdkg.graph.<id>.ref")
                    .ok()
                    .is_some_and(|norm| norm == journal.from || norm == journal.to)
        });
        if !matched {
            return Err(graph_error(
                "graph.identity_mismatch",
                format!(
                    "cannot replay migration: graph id {} at {} is no longer recorded for {} or {}",
                    authority.graph_id, journal.oid, journal.from, journal.to
                ),
            ));
        }
    } else if let Some(ref admin) = journal.worktree_admin {
        let records = cfg.graph_id_worktrees()?;
        let matched = records
            .iter()
            .any(|(id, a)| id == &authority.graph_id && a == admin);
        if !matched {
            return Err(graph_error(
                "graph.identity_mismatch",
                format!(
                    "cannot replay migration: graph id {} at {} does not match worktree admin {admin}",
                    authority.graph_id, journal.oid
                ),
            ));
        }
    }
    Ok(())
}
