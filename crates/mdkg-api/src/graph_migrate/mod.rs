//! `mdkg graph migrate-ref`: crash-safe, journaled local graph ref migration
//! (`refs/heads/mdkg-graph` -> `refs/heads/mdkg-sync` by default, or `--to`).
//!
//! Supports both ref mode (`mdkg.graph.ref` configured) and checkout mode
//! (registered graph checkout), with unified fixed-order exclusive locking
//! (`lock_graph_writer` -> `GraphLock::exclusive` -> read-only store check),
//! fail-closed crash replay via `<common>/mdkg/graph/migrating-ref.json`,
//! zero-mutation `--dry-run`, atomic multi-key config CAS, and automatic
//! `mdkg.graph.remoteRef` pinning when `mdkg.graph.remote` is configured
//! without an explicit `remoteRef` (Decision Q7A).

mod checks;
mod replay;
#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Component, Path, PathBuf};

use mdkg_format::Diagnostic;
use mdkg_format::program::BIN;
use mdkg_git::config::ConfigUpdate;
use mdkg_graph::GraphError;
use mdkg_graph::graphref::migrate::{self, ConfigExpectation, MigrationJournal};
use mdkg_graph::refwrite::{GraphLock, LockMode};
use mdkg_ops::GraphRef as _;
use mdkg_session::install::worktree;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::leases::graph::graph_error;
use crate::setup::{GRAPH, is_default_or_legacy_graph_ref};
use crate::{Call, Report};

use checks::{
    CommonConfig, check_other_worktrees, check_quiescent, normalize_graph_ref, normalize_main_ref,
    plan_remote, validate_target_ref_available, validate_target_ref_policy,
};
use replay::replay_journal;

/// `graph migrate-ref`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MigrateRefRequest {
    /// Target full branch ref under `refs/heads/` (default: `refs/heads/mdkg-sync`).
    #[serde(default)]
    pub to: Option<String>,
    /// Show the planned migration without creating files or mutating Git state.
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub dry_run: bool,
}

/// One local Git config entry updated by the migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfigChange {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    pub new: String,
}

impl From<&ConfigExpectation> for ConfigChange {
    fn from(c: &ConfigExpectation) -> Self {
        Self {
            key: c.key.clone(),
            old: c.old.clone(),
            new: c.new.clone(),
        }
    }
}

/// `graph migrate-ref`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MigrateRefData {
    /// `"ref"` or `"checkout"`.
    pub mode: String,
    /// Source full branch ref.
    pub from: String,
    /// Target full branch ref.
    pub to: String,
    /// Exact commit OID migrated.
    pub oid: String,
    /// True when `--dry-run` was requested (zero mutations performed).
    pub dry_run: bool,
    /// True when the migration actually mutated refs/config.
    pub migrated: bool,
    /// True when the graph was already on `to` and no migration was needed.
    pub already_migrated: bool,
    /// True when resuming an interrupted `migrating-ref.json` journal.
    pub replayed: bool,
    /// Local `<common>/config` updates applied (or planned on `--dry-run`).
    pub config_changes: Vec<ConfigChange>,
    /// Registered graph checkout admin directory name updated, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_admin: Option<String>,
    /// Preserved `mdkg.graph.remoteRef` value pinned automatically (Decision Q7A).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_remote_ref: Option<String>,
    /// Manual remote cutover commands when `mdkg.graph.remote` is configured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_steps: Vec<String>,
}

/// Optional test-only crash-injection point during step execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub(crate) enum CrashAfter {
    JournalWritten,
    TargetCreated,
    ConfigUpdated,
    HeadUpdated,
    SourceDeleted,
}

/// `graph.migrate_ref` registry operation.
pub(crate) fn migrate_ref(call: &Call, req: &MigrateRefRequest) -> Report<MigrateRefData> {
    crate::op::done(migrate_ref_with_warnings(call.root(), req, call.now_ms()))
}

pub(crate) fn migrate_ref_with_warnings(
    root: &Path,
    req: &MigrateRefRequest,
    now_ms: u64,
) -> Result<(MigrateRefData, Vec<Diagnostic>), GraphError> {
    migrate_ref_impl(
        root,
        req,
        now_ms,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
pub(crate) fn migrate_ref_in(
    root: &Path,
    req: &MigrateRefRequest,
    now_ms: u64,
) -> Result<MigrateRefData, GraphError> {
    migrate_ref_with_warnings(root, req, now_ms).map(|(d, _)| d)
}

pub(crate) fn migrate_ref_impl(
    root: &Path,
    req: &MigrateRefRequest,
    now_ms: u64,
    #[cfg(test)] crash_after: Option<CrashAfter>,
) -> Result<(MigrateRefData, Vec<Diagnostic>), GraphError> {
    // Release any thread-local shared ref-mode binding before taking the
    // exclusive graph lock.
    crate::leases::graph::unbind();

    let checkout = mdkg_git::check_worktree(root)
        .map_err(|e| graph_error("graph.git", format!("cannot inspect repository: {e}")))?;
    let top = checkout.top;
    let common = checkout.common;

    let write_journal = common.join("mdkg").join("graph-write.journal");
    if write_journal.try_exists().map_err(|e| {
        graph_error(
            "graph.io",
            format!("cannot inspect graph-write.journal: {e}"),
        )
    })? {
        return Err(graph_error(
            "graph.needs_repair",
            "a graph checkout write journal (graph-write.journal) is present",
        )
        .with_hint(format!(
            "finish or repair the graph checkout before running `{BIN} graph migrate-ref`"
        )));
    }

    let registered = worktree::registered_graph_checkout(&top).map_err(|e| e.into_graph_error())?;

    // Unified global lock order shared with checkout writers (F5, G22):
    // 1. lock_graph_writer on the registered graph checkout (matches main.rs:1642)
    // 2. GraphLock::exclusive (matches entries/env.rs:136; acquired in BOTH modes)
    // 3. Read-only coordinator store inspection inside `check_quiescent`
    let _writer_lock = if req.dry_run {
        None
    } else if let Some(ref graph_checkout) = registered {
        worktree::lock_graph_writer(graph_checkout).map_err(|e| e.into_graph_error())?
    } else {
        None
    };
    let _graph_lock = if req.dry_run {
        None
    } else {
        Some(
            GraphLock::exclusive(&common, LockMode::Local)
                .map_err(|e| graph_error(e.code(), e.to_string()))?,
        )
    };

    // Re-check write journal under both locks to eliminate TOCTOU.
    if write_journal.try_exists().map_err(|e| {
        graph_error(
            "graph.io",
            format!("cannot inspect graph-write.journal: {e}"),
        )
    })? {
        return Err(graph_error(
            "graph.needs_repair",
            "a graph checkout write journal (graph-write.journal) appeared under lock",
        ));
    }

    if let Some(journal) =
        migrate::read_journal(&common).map_err(|e| graph_error(e.code, e.message))?
    {
        return replay_journal(
            &top,
            &common,
            registered.as_deref(),
            journal,
            req,
            now_ms,
            #[cfg(test)]
            crash_after,
        );
    }

    fresh_migrate(
        &top,
        &common,
        registered.as_deref(),
        req,
        now_ms,
        #[cfg(test)]
        crash_after,
    )
}

fn fresh_migrate(
    top: &Path,
    common: &Path,
    registered: Option<&Path>,
    req: &MigrateRefRequest,
    now_ms: u64,
    #[cfg(test)] crash_after: Option<CrashAfter>,
) -> Result<(MigrateRefData, Vec<Diagnostic>), GraphError> {
    let cfg = CommonConfig::read(top, common)?;
    let target = req.to.as_deref().unwrap_or(GRAPH);
    let main_ref = cfg
        .single("mdkg.mainref")?
        .map(|raw| normalize_main_ref(top, &raw))
        .transpose()?;

    let configured_ref = cfg.single("mdkg.graph.ref")?;
    let (mode, from, oid, worktree_admin, symbolic_head, mut config_plan) = if let Some(raw_ref) =
        configured_ref
    {
        let from = normalize_graph_ref(&raw_ref, "mdkg.graph.ref")?;
        let graph = mdkg_graph::graphref::resolve(top)
            .map_err(|e| graph_error(e.code, e.message))?
            .ok_or_else(|| graph_error("graph.ref_missing", "no active graph ref is configured"))?;
        let oid = require_direct_commit(top, common, &from)?;
        let authority = mdkg_graph::graphref::authority_at(top, &oid)
            .map_err(|e| graph_error(e.code, e.message))?;
        graph
            .check_identity(&authority.graph_id)
            .map_err(|e| graph_error(e.code, e.message))?;

        if from == target {
            return Ok((
                already_migrated_data("ref", from, oid, req.dry_run),
                Vec::new(),
            ));
        }

        // Match identity records using resolver normalization and journal
        // exact original raw values as `old` (F3).
        let mut plan = Vec::new();
        let mut id_refs = cfg.graph_id_refs()?;
        id_refs.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, raw_current) in id_refs {
            if normalize_graph_ref(&raw_current, "mdkg.graph.<id>.ref")
                .ok()
                .is_some_and(|norm| norm == from)
            {
                plan.push(ConfigExpectation {
                    key: format!("mdkg.graph.{id}.ref"),
                    old: Some(raw_current),
                    new: target.to_owned(),
                });
            }
        }
        plan.push(ConfigExpectation {
            key: "mdkg.graph.ref".to_owned(),
            old: Some(raw_ref),
            new: target.to_owned(),
        });

        // If a registered graph checkout also points at `from`, keep it in sync.
        let (admin, sym) = registered_admin_pointing_at(common, registered, &from)?;
        ("ref".to_owned(), from, oid, admin, sym, plan)
    } else {
        let graph_checkout = registered.ok_or_else(|| {
            graph_error(
                "graph.ref_missing",
                "neither mdkg.graph.ref nor a registered graph checkout is configured",
            )
        })?;
        if !is_default_or_legacy_graph_ref(target) {
            return Err(graph_error(
                "graph.ref_invalid",
                format!(
                    "in checkout mode, target ref must be {GRAPH} (got {target}); \
                         switch to ref mode to use a custom graph ref"
                ),
            ));
        }
        let wt = mdkg_git::check_worktree_with_trust(
            graph_checkout,
            &mdkg_git::WorktreeTrust {
                common: Some(common.to_path_buf()),
                worktree: Some(graph_checkout.to_path_buf()),
            },
        )
        .map_err(|e| {
            graph_error(
                "graph.checkout_missing",
                format!("cannot inspect registered graph checkout: {e}"),
            )
        })?;
        if mdkg_git::refs::is_reftable_git_dir(&wt.git_dir) {
            return Err(graph_error(
                "graph.unsupported",
                "migrating a registered graph checkout HEAD on a reftable repository is not supported",
            ));
        }
        let admin = extract_admin_name(common, &wt.git_dir)?;
        let from = mdkg_git::with_worktree_trust(
            &mdkg_git::WorktreeTrust {
                common: Some(common.to_path_buf()),
                worktree: Some(graph_checkout.to_path_buf()),
            },
            || mdkg_git::symbolic_ref(graph_checkout, "HEAD"),
        )
        .map_err(|e| {
            graph_error(
                "graph.ref_invalid",
                format!("cannot read registered graph checkout HEAD: {e}"),
            )
        })?
        .ok_or_else(|| {
            graph_error(
                "graph.ref_invalid",
                "registered graph checkout HEAD is detached; attach it before migrating",
            )
        })?;
        if !from.starts_with("refs/heads/") {
            return Err(graph_error(
                "graph.ref_invalid",
                format!("registered graph checkout HEAD ({from}) is not under refs/heads/"),
            ));
        }
        let oid = require_direct_commit(top, common, &from)?;
        verify_checkout_identity(top, &oid, &cfg, &admin)?;

        if from == target {
            return Ok((
                already_migrated_data("checkout", from, oid, req.dry_run),
                Vec::new(),
            ));
        }

        (
            "checkout".to_owned(),
            from.clone(),
            oid,
            Some(admin),
            Some(from),
            Vec::new(),
        )
    };

    // Refuse reftable worktree HEAD migration before writing the journal (F11).
    if let Some(ref admin) = worktree_admin {
        let git_dir = validated_admin_dir(common, admin)?;
        if mdkg_git::refs::is_reftable_git_dir(&git_dir) {
            return Err(graph_error(
                "graph.unsupported",
                "migrating a registered graph checkout HEAD on a reftable repository is not supported",
            ));
        }
    }

    // Validate target policy, target availability (incl. D/F conflicts, F9),
    // other worktrees, pending state, and active leases/turns.
    let protected = protected_branches(top, common, Some(&oid), main_ref.as_deref());
    validate_target_ref_policy(target, main_ref.as_deref(), &protected)?;
    validate_target_ref_available(top, common, target)?;
    check_other_worktrees(top, common, &from, target, registered)?;
    let warnings = check_quiescent(common, &cfg, now_ms, req.dry_run)?;

    // Decision Q7A + F10: auto-pin mdkg.graph.remoteRef when mdkg.graph.remote
    // is set and remoteRef is unset, and validate `to` against `check_remote_ref`.
    let (pin_remote_ref, remote_steps) =
        plan_remote(common, &cfg, &from, target, main_ref.as_deref(), &protected)?;
    if let Some(ref pin) = pin_remote_ref {
        config_plan.insert(
            0,
            ConfigExpectation {
                key: "mdkg.graph.remoteRef".to_owned(),
                old: None,
                new: pin.clone(),
            },
        );
    }

    // Preflight every config write before touching disk.
    let config_file = common.join("config");
    for entry in &config_plan {
        mdkg_git::config::check_set(&config_file, &entry.key).map_err(|e| {
            graph_error(
                "graph.config_invalid",
                format!("cannot update local Git config key {}: {e}", entry.key),
            )
        })?;
    }

    let journal = MigrationJournal {
        version: migrate::JOURNAL_VERSION,
        mode: mode.clone(),
        from: from.clone(),
        to: target.to_owned(),
        oid: oid.clone(),
        config: config_plan.clone(),
        worktree_admin: worktree_admin.clone(),
        symbolic_head,
        pin_remote_ref: pin_remote_ref.clone(),
    };

    if req.dry_run {
        return Ok((
            MigrateRefData {
                mode,
                from,
                to: target.to_owned(),
                oid,
                dry_run: true,
                migrated: false,
                already_migrated: false,
                replayed: false,
                config_changes: config_plan.iter().map(ConfigChange::from).collect(),
                worktree_admin,
                pinned_remote_ref: pin_remote_ref,
                remote_steps,
            },
            warnings,
        ));
    }

    // Step 0: atomically write durable journal before mutating any ref or config.
    migrate::write_journal(common, &journal).map_err(|e| graph_error(e.code, e.message))?;
    #[cfg(test)]
    if crash_after == Some(CrashAfter::JournalWritten) {
        return Err(graph_error(
            "graph.io",
            "injected crash after journal write",
        ));
    }

    let data = execute_steps(
        common,
        &journal,
        remote_steps,
        false,
        #[cfg(test)]
        crash_after,
    )?;
    Ok((data, warnings))
}

pub(super) fn execute_steps(
    common: &Path,
    journal: &MigrationJournal,
    remote_steps: Vec<String>,
    replayed: bool,
    #[cfg(test)] crash_after: Option<CrashAfter>,
) -> Result<MigrateRefData, GraphError> {
    // Step 1: CAS-create `to` at `journal.oid` if absent, verify exact OID,
    // and enforce parent directory sync barrier even on replay (F4, F7).
    let to_oid = mdkg_git::refs::ref_direct_oid(common, &journal.to)
        .map_err(|e| graph_error("graph.git", format!("cannot read {}: {e}", journal.to)))?;
    match to_oid.as_deref() {
        None => {
            mdkg_git::refs::update_ref_no_deref(
                common,
                &journal.to,
                Some(&journal.oid),
                None,
                Some("mdkg: migrate graph ref"),
            )
            .map_err(|e| graph_error("graph.git", format!("cannot create {}: {e}", journal.to)))?;
        }
        Some(actual) if actual == journal.oid => {
            mdkg_git::refs::sync_ref_parent_dir(common, &journal.to).map_err(|e| {
                graph_error(
                    "graph.io",
                    format!("cannot sync {} parent dir: {e}", journal.to),
                )
            })?;
        }
        Some(actual) => {
            return Err(graph_error(
                "graph.migrating_ref",
                format!(
                    "target ref {} moved to {actual} (journal expects {})",
                    journal.to, journal.oid
                ),
            ));
        }
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfter::TargetCreated) {
        return Err(graph_error(
            "graph.io",
            "injected crash after target ref creation",
        ));
    }

    // Step 2: atomically verify and apply ALL `<common>/config` keys under ONE
    // `config.lock` and ONE atomic rename + `sync_dir` (F7).
    if !journal.config.is_empty() {
        let config_file = common.join("config");
        let updates: Vec<ConfigUpdate<'_>> = journal
            .config
            .iter()
            .map(|e| ConfigUpdate {
                key: e.key.as_str(),
                expected_old: e.old.as_deref(),
                new: e.new.as_str(),
            })
            .collect();
        mdkg_git::config::set_batch_cas(&config_file, &updates).map_err(|e| {
            graph_error(
                "graph.migrating_ref",
                format!("cannot update local Git config atomically: {e}"),
            )
        })?;
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfter::ConfigUpdated) {
        return Err(graph_error(
            "graph.io",
            "injected crash after config update",
        ));
    }

    // Step 3: CAS-update registered graph checkout HEAD if recorded (F4, F11).
    if let (Some(admin), Some(old_head)) = (&journal.worktree_admin, &journal.symbolic_head) {
        let git_dir = validated_admin_dir(common, admin)?;
        mdkg_git::refs::set_symbolic_ref_cas(&git_dir, "HEAD", old_head, &journal.to).map_err(
            |e| {
                graph_error(
                    "graph.git",
                    format!("cannot update worktree {admin} HEAD to {}: {e}", journal.to),
                )
            },
        )?;
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfter::HeadUpdated) {
        return Err(graph_error(
            "graph.io",
            "injected crash after worktree HEAD update",
        ));
    }

    // Step 4: re-verify `to` is STILL at `journal.oid` immediately before
    // no-deref CAS-deleting `from` strictly last, then sync `from` parent dir (F4, F7).
    let verified_to = mdkg_git::refs::ref_direct_oid(common, &journal.to)
        .map_err(|e| graph_error("graph.git", format!("cannot re-verify {}: {e}", journal.to)))?;
    if verified_to.as_deref() != Some(journal.oid.as_str()) {
        return Err(graph_error(
            "graph.migrating_ref",
            format!(
                "refusing to delete {}: target ref {} is {:?} (expected {})",
                journal.from, journal.to, verified_to, journal.oid
            ),
        ));
    }
    let from_oid = mdkg_git::refs::ref_direct_oid(common, &journal.from)
        .map_err(|e| graph_error("graph.git", format!("cannot read {}: {e}", journal.from)))?;
    if from_oid.is_some() {
        mdkg_git::refs::update_ref_no_deref(
            common,
            &journal.from,
            None,
            Some(&journal.oid),
            Some("mdkg: finish graph ref migration"),
        )
        .map_err(|e| graph_error("graph.git", format!("cannot delete {}: {e}", journal.from)))?;
    } else {
        mdkg_git::refs::sync_ref_parent_dir(common, &journal.from).map_err(|e| {
            graph_error(
                "graph.io",
                format!("cannot sync {} parent dir: {e}", journal.from),
            )
        })?;
    }
    #[cfg(test)]
    if crash_after == Some(CrashAfter::SourceDeleted) {
        return Err(graph_error(
            "graph.io",
            "injected crash after source ref deletion",
        ));
    }

    // Step 5: unlink durable journal + sync_dir.
    migrate::remove_journal(common).map_err(|e| graph_error(e.code, e.message))?;

    Ok(MigrateRefData {
        mode: journal.mode.clone(),
        from: journal.from.clone(),
        to: journal.to.clone(),
        oid: journal.oid.clone(),
        dry_run: false,
        migrated: true,
        already_migrated: false,
        replayed,
        config_changes: journal.config.iter().map(ConfigChange::from).collect(),
        worktree_admin: journal.worktree_admin.clone(),
        pinned_remote_ref: journal.pin_remote_ref.clone(),
        remote_steps,
    })
}

fn already_migrated_data(
    mode: &str,
    reference: String,
    oid: String,
    dry_run: bool,
) -> MigrateRefData {
    MigrateRefData {
        mode: mode.to_owned(),
        from: reference.clone(),
        to: reference,
        oid,
        dry_run,
        migrated: false,
        already_migrated: true,
        replayed: false,
        config_changes: Vec::new(),
        worktree_admin: None,
        pinned_remote_ref: None,
        remote_steps: Vec::new(),
    }
}

fn require_direct_commit(top: &Path, common: &Path, reference: &str) -> Result<String, GraphError> {
    let oid = mdkg_git::refs::ref_direct_oid(common, reference)
        .map_err(|e| graph_error("graph.ref_invalid", format!("source ref {reference}: {e}")))?
        .ok_or_else(|| {
            graph_error(
                "graph.ref_missing",
                format!("source ref {reference} does not exist"),
            )
        })?;
    let commit = mdkg_git::rev_verify(top, &format!("{oid}^{{commit}}"))
        .map_err(|e| graph_error("graph.git", format!("cannot verify commit {oid}: {e}")))?
        .ok_or_else(|| {
            graph_error(
                "graph.ref_invalid",
                format!("source ref {reference} ({oid}) does not point to a commit"),
            )
        })?;
    Ok(commit)
}

fn verify_checkout_identity(
    top: &Path,
    oid: &str,
    cfg: &CommonConfig,
    admin: &str,
) -> Result<(), GraphError> {
    let authority =
        mdkg_graph::graphref::authority_at(top, oid).map_err(|e| graph_error(e.code, e.message))?;
    let records = cfg.graph_id_worktrees()?;
    let matched = records
        .iter()
        .any(|(id, a)| id == &authority.graph_id && a == admin);
    if !matched {
        return Err(graph_error(
            "graph.identity_mismatch",
            format!(
                "graph id {} at {oid} does not match registered checkout admin {admin}",
                authority.graph_id
            ),
        ));
    }
    Ok(())
}

fn registered_admin_pointing_at(
    common: &Path,
    registered: Option<&Path>,
    from: &str,
) -> Result<(Option<String>, Option<String>), GraphError> {
    let Some(graph_checkout) = registered else {
        return Ok((None, None));
    };
    let wt = mdkg_git::check_worktree_with_trust(
        graph_checkout,
        &mdkg_git::WorktreeTrust {
            common: Some(common.to_path_buf()),
            worktree: Some(graph_checkout.to_path_buf()),
        },
    )
    .map_err(|e| {
        graph_error(
            "graph.checkout_missing",
            format!("cannot inspect registered graph checkout: {e}"),
        )
    })?;
    let head = mdkg_git::with_worktree_trust(
        &mdkg_git::WorktreeTrust {
            common: Some(common.to_path_buf()),
            worktree: Some(graph_checkout.to_path_buf()),
        },
        || mdkg_git::symbolic_ref(graph_checkout, "HEAD"),
    )
    .map_err(|e| {
        graph_error(
            "graph.git",
            format!("cannot inspect graph checkout HEAD: {e}"),
        )
    })?;
    if head.as_deref() == Some(from) {
        let admin = extract_admin_name(common, &wt.git_dir)?;
        Ok((Some(admin), Some(from.to_owned())))
    } else {
        Ok((None, None))
    }
}

fn extract_admin_name(common: &Path, git_dir: &Path) -> Result<String, GraphError> {
    if git_dir.parent() != Some(common.join("worktrees").as_path()) {
        return Err(graph_error(
            "graph.checkout_missing",
            "registered graph checkout is not a linked worktree under common/worktrees",
        ));
    }
    git_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            graph_error(
                "graph.checkout_missing",
                "registered graph checkout admin name is not valid UTF-8",
            )
        })
}

pub(super) fn validated_admin_dir(common: &Path, admin: &str) -> Result<PathBuf, GraphError> {
    let mut comps = Path::new(admin).components();
    if !matches!(comps.next(), Some(Component::Normal(_))) || comps.next().is_some() {
        return Err(graph_error(
            "graph.migrating_ref",
            format!("invalid worktree admin name {admin:?} in migration journal"),
        ));
    }
    let dir = common.join("worktrees").join(admin);
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => Ok(dir),
        _ => Err(graph_error(
            "graph.migrating_ref",
            format!(
                "worktree admin directory {} is missing or not a directory",
                dir.display()
            ),
        )),
    }
}

pub(super) fn read_symbolic_head(git_dir: &Path) -> Result<String, GraphError> {
    let raw = fs::read_to_string(git_dir.join("HEAD")).map_err(|e| {
        graph_error(
            "graph.migrating_ref",
            format!("cannot read worktree HEAD: {e}"),
        )
    })?;
    raw.trim()
        .strip_prefix("ref: ")
        .map(str::to_owned)
        .ok_or_else(|| {
            graph_error(
                "graph.migrating_ref",
                format!("worktree HEAD is not a symbolic ref: {}", raw.trim()),
            )
        })
}

pub(super) fn protected_branches(
    top: &Path,
    common: &Path,
    oid: Option<&str>,
    main_ref: Option<&str>,
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let authority = match oid {
        Some(commit) => mdkg_graph::graphref::authority_at(top, commit).ok(),
        None => mdkg_graph::graphref::authority(top).ok(),
    };
    if let Some(authority) = authority {
        for def in authority.definitions.values() {
            if let Some(list) = def.value.get("protect").and_then(|v| v.as_array()) {
                names.extend(list.iter().filter_map(|v| v.as_str()).map(str::to_owned));
            }
        }
    }
    names.extend(mdkg_session::hooks::github_protected(common));
    mdkg_session::branch::protected_refs(
        &mdkg_session::branch::ProtectedRefs {
            main_ref,
            ..Default::default()
        },
        &names,
    )
}
