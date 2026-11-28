//! `mdkg migrate`: brings a 0.6.0 graph onto 0.7.0, migrating identities
//! and separating knowledge from work history.
//!
//! - `--dry-run` prints the plan and its hash, and writes the full plan and
//!   the `--rewrite-refs` patch for review.
//! - `--apply <hash>` applies exactly that plan in one commit, after
//!   backing up the graph, the store and the base commit.
//! - `--rollback` reverts it from the backups.
//! - `--status` shows how far the last migration got.
//! - `--restore-history` with `--dry-run` or `--apply <hash>` brings back
//!   into git the work history a migration moved to the store.

// Migrating a branch against an already-migrated main: cut from 0.7.1
// (decided 2026-10-28). Only `migrated_main_of` is used.
#[allow(dead_code)]
mod against;
mod apply;
mod checkout;
mod classify;
mod gather;
mod gitops;
mod mint;
mod plan;
mod records;
mod restore;
mod rewrite;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::migration_fs::{partial_of, write_atomic};
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::leases::repo::Repo;
use crate::store::git_error;
use crate::{Call, Report};
use apply::{Ctx, Journal, Stage, StoreImport};
use plan::{Action, FileChange, Plan, PlanWarning};

/// The host's discovery of legacy projection names at a checkout's graph root.
pub type ProjectionDiscovery = fn(&Path, &serde_json::Value) -> Vec<&'static str>;

/// Faults used to exercise migration crash recovery and races in debug builds.
/// A host that doesn't supply them has no process or filesystem fault hooks.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Faults {
    pub crash: Option<fn() -> !>,
    pub after_stage: Option<String>,
    pub after_swaps: Option<String>,
    pub race_file: Option<(String, String)>,
    pub race_index: Option<String>,
    pub race_unmerged: Option<String>,
    pub break_staged: bool,
    pub race_graph: Option<String>,
    pub in_swap_back: bool,
    pub after_keep: bool,
    pub race_store: bool,
    pub restore_mid_file: bool,
    pub restore_after_writes: Option<String>,
    pub restore_fail_index: bool,
}

impl Faults {
    fn crash_if(&self, condition: bool) {
        if cfg!(debug_assertions)
            && condition
            && let Some(crash) = self.crash
        {
            crash();
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlanRequest {
    #[serde(default, deserialize_with = "crate::op::flag")]
    restore_history: bool,
    #[serde(default, deserialize_with = "crate::op::flag")]
    rewrite_refs: bool,
    #[serde(default, rename = "force", deserialize_with = "crate::op::flag")]
    _force: bool,
    work_history: Option<plan::History>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApplyRequest {
    apply: String,
    #[serde(default, deserialize_with = "crate::op::flag")]
    restore_history: bool,
    #[serde(default, deserialize_with = "crate::op::flag")]
    rewrite_refs: bool,
    #[serde(default, rename = "force", deserialize_with = "crate::op::flag")]
    _force: bool,
    work_history: Option<plan::History>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RollbackRequest {
    #[serde(default, deserialize_with = "crate::op::flag")]
    force: bool,
    #[serde(default, rename = "rewrite_refs", deserialize_with = "crate::op::flag")]
    _rewrite_refs: bool,
    // The CLI has always accepted this flag in rollback and status modes.
    #[serde(rename = "work_history")]
    _work_history: Option<plan::History>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatusRequest {
    #[serde(default, rename = "force", deserialize_with = "crate::op::flag")]
    _force: bool,
    #[serde(default, rename = "rewrite_refs", deserialize_with = "crate::op::flag")]
    _rewrite_refs: bool,
    #[serde(rename = "work_history")]
    _work_history: Option<plan::History>,
}

pub(crate) fn plan_op(call: &Call, req: &PlanRequest) -> Report<MigrateData> {
    in_checkout(call, |_| {
        if !req.restore_history {
            return dry_run(call, req.work_history);
        }
        require_restore_options(req.work_history, req.rewrite_refs)?;
        restore::plan_restore(call).map(|(_, p)| {
            let stage = if p.files.is_empty() {
                "nothing-to-restore"
            } else {
                "planned"
            };
            let mut data = restore_data(&p, stage, None);
            // Not part of the plan or its hash: the apply finishes it first.
            data.warnings.extend(restore::unfinished_warning(call));
            Report::ok(data)
        })
    })
}

pub(crate) fn apply_op(call: &Call, req: &ApplyRequest) -> Report<MigrateData> {
    in_checkout(call, |notices| {
        if !req.restore_history {
            return apply_plan(
                call,
                &req.apply,
                req.rewrite_refs,
                req.work_history,
                notices,
            );
        }
        require_restore_options(req.work_history, req.rewrite_refs)?;
        restore::apply_restore(call, &req.apply).map(|(p, commit)| {
            let stage = if commit.is_some() {
                "done"
            } else {
                "nothing-to-restore"
            };
            Report::ok(restore_data(&p, stage, commit))
        })
    })
}

pub(crate) fn rollback_op(call: &Call, req: &RollbackRequest) -> Report<MigrateData> {
    in_checkout(call, |notices| rollback(call, req.force, notices))
}

pub(crate) fn status_op(call: &Call, _: &StatusRequest) -> Report<MigrateData> {
    in_checkout(call, |_| status(call))
}

fn require_restore_options(
    history: Option<plan::History>,
    rewrite_refs: bool,
) -> Result<(), GraphError> {
    if history.is_some() || rewrite_refs {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "restore-history conflicts with work-history and rewrite-refs",
        ));
    }
    Ok(())
}

fn in_checkout(
    call: &Call,
    run: impl FnOnce(&mut Vec<Diagnostic>) -> Result<Report<MigrateData>, GraphError>,
) -> Report<MigrateData> {
    let mut notices = Vec::new();
    let result = checkout::prepare(call).and_then(|_writer| run(&mut notices));
    let mut report = result.unwrap_or_else(crate::op::failed);
    for notice in notices {
        if !report.diagnostics.contains(&notice) {
            report.diagnostics.push(notice);
        }
    }
    report
}

fn open_repo(call: &Call, root: &Path) -> Result<Repo, GraphError> {
    Repo::open(root, call.inputs.git_config_files.as_deref(), None)
}

fn open_store(
    call: &Call,
    repo: &Repo,
    notices: &mut Vec<Diagnostic>,
) -> Result<mdkg_coord_sqlite::Store, GraphError> {
    let store = repo.store_with_ttl(call.clock().lease_ttl_ms)?;
    notices.extend(crate::store::upgrade_notices(&store));
    Ok(store)
}

/// How many of each.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Counts {
    /// Nodes that stay, with new ids.
    pub nodes: usize,
    /// Of those, checkpoints and finished tests kept in git as nodes.
    pub kept_in_git: usize,
    /// Of those, tier C nodes kept as plain nodes.
    pub tier_c: usize,
    /// Checkpoints that became log records.
    pub checkpoints: usize,
    /// Finished tests that became check results.
    pub check_results: usize,
    /// Every log record: those, plus legacy events and review records.
    pub records: usize,
    pub legacy_events: usize,
    pub review_records: usize,
    pub files_written: usize,
    pub files_deleted: usize,
    /// Files outside the graph the patch changes.
    pub patch_files: usize,
}

/// The backups an apply takes.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Backups {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_snapshot: Option<String>,
    pub graph_copy: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MigrateData {
    /// The plan's hash.
    pub plan: String,
    /// planned (dry run), or the migration's stage: done, rolled-back, or
    /// where it stopped.
    pub stage: String,
    pub base: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub graph_id: String,
    /// Where the work history goes: `git` (it stays) or `store` (it
    /// becomes log records and leaves git). The plan's hash covers it.
    pub work_history: String,
    /// Why the work history goes there.
    pub work_history_reason: String,
    /// The workspaces the migration converts, each in place; the hash
    /// covers them.
    pub workspaces: Vec<plan::PlanWorkspace>,
    /// What the plan took from the migrated main it was made against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub against: Option<against::Against>,
    pub counts: Counts,
    /// Changes inside the graph.
    pub files: Vec<FileChange>,
    /// Changes outside it (applied only with --rewrite-refs).
    pub patch: Vec<FileChange>,
    pub warnings: Vec<PlanWarning>,
    /// The full plan, with every new file's content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_file: Option<String>,
    /// The --rewrite-refs patch, as a unified diff.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backups: Option<Backups>,
    /// With --restore-history: what comes back into git, and from where.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore: Option<restore::Restored>,
}

/// A plan as it's kept on disk: the plan, and every new file's content.
#[derive(Debug, Serialize, Deserialize)]
struct StoredPlan {
    hash: String,
    plan: Plan,
    contents: BTreeMap<String, String>,
}

fn store_plan(path: &Path, p: &Plan, hash: &str) -> Result<(), GraphError> {
    let contents = p
        .files
        .iter()
        .chain(&p.patch)
        .filter_map(|f| Some((f.path.clone(), f.content.clone()?)))
        .collect();
    let stored = StoredPlan {
        hash: hash.to_string(),
        plan: p.clone(),
        contents,
    };
    let bytes = serde_json::to_vec(&stored).unwrap_or_default();
    write_atomic(path, &bytes)
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("writing the plan: {e}")))
}

/// Refuses to carry on a plan made against a migrated main by an earlier
/// build: that mode is cut from 0.7.1, and its records may not be safe to
/// import. `--status` still reads it, and `--rollback` undoes it.
fn resumable(p: &Plan) -> Result<(), GraphError> {
    match &p.against {
        None => Ok(()),
        Some(a) => Err(GraphError::conflict(
            Code::MigrateUnsupported,
            format!(
                "this unfinished migration was planned against {}, which this release \
                 doesn't carry out",
                a.reference
            ),
        )
        .with_hint(
            "undo it with `migrate --rollback`, then see the guide's \"Branches that merge \
             later\"",
        )),
    }
}

fn load_plan(path: &Path, hash: &str) -> Result<Plan, GraphError> {
    let bad = |why: String| {
        GraphError::failure(
            Code::MigrateStepFailed,
            format!("the stored plan {} {why}", path.display()),
        )
    };
    let bytes = fs::read(path).map_err(|e| bad(format!("can't be read: {e}")))?;
    let stored: StoredPlan =
        serde_json::from_slice(&bytes).map_err(|e| bad(format!("can't be read: {e}")))?;
    let mut p = stored.plan;
    for f in p.files.iter_mut().chain(p.patch.iter_mut()) {
        f.content = stored.contents.get(&f.path).cloned();
    }
    if p.hash() != hash {
        return Err(bad("doesn't match its hash".into()));
    }
    Ok(p)
}

fn counts(p: &Plan) -> Counts {
    use records::RecordKind;
    let kind = |k: RecordKind| p.records.iter().filter(|r| r.kind == k).count();
    Counts {
        nodes: p.nodes.iter().filter(|n| n.id.is_some()).count(),
        kept_in_git: p
            .nodes
            .iter()
            .filter(|n| n.id.is_some() && matches!(n.plane.as_str(), "checkpoint" | "check-result"))
            .count(),
        tier_c: p.nodes.iter().filter(|n| n.plane == "tier-c").count(),
        checkpoints: kind(RecordKind::LegacyCheckpoint),
        check_results: kind(RecordKind::CheckResult),
        records: p.records.len(),
        legacy_events: kind(RecordKind::LegacyEvent),
        review_records: kind(RecordKind::ReviewRecord),
        files_written: p.files.iter().filter(|f| f.action == Action::Write).count(),
        files_deleted: p
            .files
            .iter()
            .filter(|f| f.action == Action::Delete)
            .count(),
        patch_files: p.patch.len(),
    }
}

fn data(
    p: &Plan,
    hash: &str,
    stage: &str,
    folder: Option<&Path>,
    journal: Option<&Journal>,
) -> MigrateData {
    let file = |name: &str| {
        folder
            .map(|f| f.join(name))
            .filter(|f| f.exists())
            .map(|f| f.display().to_string())
    };
    MigrateData {
        plan: hash.to_string(),
        stage: stage.to_string(),
        base: p.base.clone(),
        commit: journal.and_then(|j| j.commit.clone()),
        graph_id: p.graph_id.clone(),
        work_history: p.history.as_str().to_string(),
        work_history_reason: p.history_reason.clone(),
        workspaces: p.workspaces.clone(),
        against: p.against.clone(),
        counts: counts(p),
        files: p.files.clone(),
        patch: p.patch.clone(),
        warnings: {
            let mut w = p.warnings.clone();
            // A path recorded before its move that a crash stopped isn't
            // there: the next run moves the graph there, or records anew.
            for kept in journal
                .into_iter()
                .flat_map(|j| &j.kept)
                .filter(|k| Path::new(k).exists())
            {
                w.push(plan::PlanWarning {
                    code: "migrate.rejected_kept".into(),
                    path: None,
                    message: format!(
                        "a graph that didn't validate, with anything saved into it while it \
                         was in place, is kept in {kept}: check it for edits to bring back"
                    ),
                });
            }
            w
        },
        plan_file: file("plan.json"),
        patch_file: file("rewrite-refs.patch"),
        backups: journal.map(|j| Backups {
            tag: j.tag.clone(),
            store_snapshot: j.snapshot.as_ref().map(|s| s.display().to_string()),
            graph_copy: j.folder.join("mdkg").display().to_string(),
        }),
        restore: None,
    }
}

fn restore_data(p: &restore::RestorePlan, stage: &str, commit: Option<String>) -> MigrateData {
    MigrateData {
        plan: p.hash(),
        stage: stage.to_string(),
        base: p.base.clone(),
        commit,
        graph_id: p.graph_id.clone(),
        work_history: plan::History::Git.as_str().to_string(),
        work_history_reason: "restoring it to git".into(),
        workspaces: Vec::new(),
        against: None,
        counts: Counts {
            kept_in_git: p.restored.checkpoints + p.restored.check_results,
            files_written: p.files.len(),
            ..Counts::default()
        },
        files: p.files.clone(),
        patch: Vec::new(),
        warnings: p.warnings.clone(),
        plan_file: None,
        patch_file: None,
        backups: None,
        restore: Some(p.restored.clone()),
    }
}

/// The graph folders this migration replaces, one per enabled workspace:
/// relative to the repository's top (`.mdkg/`, `aux/.mdkg/`), and
/// absolute. The workspace at the graph's root comes first, then the rest
/// in alias order. An identity v2 graph must have one workspace, since its
/// reader doesn't say which workspace a node is in.
fn graph_folders(repo: &Repo, root: &Path) -> Result<Vec<(String, PathBuf)>, GraphError> {
    let v2 = mdkg_graph::identity_v2::is_identity_v2(root);
    let cfg = if v2 {
        mdkg_graph::config::load_identity_v2(root)?
    } else {
        mdkg_graph::config::load(root)?
    };
    let dirs = gather::workspace_folders(&cfg, &repo.prefix);
    if dirs.is_empty() {
        return Err(GraphError::failure(
            Code::MigrateUnsupported,
            "the graph has no enabled workspace",
        ));
    }
    if v2 && dirs.len() > 1 {
        return Err(GraphError::failure(
            Code::MigrateUnsupported,
            format!(
                "the identity v2 graph has {} enabled workspaces",
                dirs.len()
            ),
        )
        .with_hint(
            "migrate migrates an identity v2 graph of one workspace; keep using mdkg 0.6.x \
             on this graph, since 0.7's other commands refuse identity format v2. See \
             docs/migrating-from-0.6.md",
        ));
    }
    let home = format!("{}.mdkg", repo.prefix);
    let mut ordered: Vec<&(String, String)> = dirs.iter().filter(|(_, d)| *d == home).collect();
    ordered.extend(dirs.iter().filter(|(_, d)| *d != home));
    let mut out = Vec::new();
    for (alias, rel) in ordered {
        let rel_prefix = format!("{rel}/");
        if let Some((other, _)) = dirs
            .iter()
            .find(|(a, d)| a != alias && rel_prefix.starts_with(&format!("{d}/")))
        {
            return Err(GraphError::failure(
                Code::MigrateUnsupported,
                format!("workspace {alias}'s folder {rel} is inside workspace {other}'s"),
            ));
        }
        let dir = repo.top.join(rel);
        let meta = fs::symlink_metadata(&dir)
            .map_err(|e| GraphError::failure(Code::IoReadFailed, format!("reading {rel}: {e}")))?;
        if !meta.is_dir() {
            return Err(GraphError::failure(
                Code::MigrateUnsupported,
                format!("{rel} is a link or a file, not a folder"),
            ));
        }
        let links = apply::links_in(&dir)
            .map_err(|e| GraphError::failure(Code::IoReadFailed, format!("reading {rel}: {e}")))?;
        if !links.is_empty() {
            let shown: Vec<&str> = links.iter().take(5).map(String::as_str).collect();
            return Err(GraphError::failure(
                Code::MigrateUnsupported,
                format!(
                    "the graph folder {rel} holds symbolic links: {}",
                    shown.join(", ")
                ),
            )
            .with_hint(
                "replace each link with the file or folder it names, commit, and plan again",
            ));
        }
        out.push((rel_prefix, dir));
    }
    Ok(out)
}

/// Refuses a graph that's already on 0.7.0.
fn not_migrated(p: &plan::Source) -> Result<(), GraphError> {
    let migrated = (!p.graph_id_minted && p.v2.is_none())
        || p.nodes.iter().any(|n| {
            n.content
                .lines()
                .take_while(|l| !l.is_empty())
                .any(|l| l.starts_with("legacy_id:"))
        });
    if migrated {
        return Err(GraphError::conflict(
            Code::MigrateAlreadyMigrated,
            "this graph already has a graph_id or migrated nodes",
        )
        .with_hint("there's nothing to migrate; `migrate --status` shows the last migration"));
    }
    Ok(())
}

/// The graph's source. A branch whose main is already migrated is refused:
/// migrating it against main is not supported by this release.
fn source_for(
    call: &Call,
    history: Option<plan::History>,
) -> Result<(Repo, plan::Source), GraphError> {
    let (repo, source) = gather::gather(call, call.folder(), true, history)?;
    not_migrated(&source)?;
    if let Some(main) = against::migrated_main_of(&repo, &source)? {
        return Err(GraphError::conflict(
            Code::MigrateUnsupported,
            format!(
                "{main} is already migrated: this release can't migrate a branch cut \
                 before main's migration"
            ),
        )
        .with_hint(crate::doctor::migration::branch_cut_hint()));
    }
    Ok((repo, source))
}

fn dry_run(call: &Call, history: Option<plan::History>) -> Result<Report<MigrateData>, GraphError> {
    let root = call.folder();
    let (repo, source) = source_for(call, history)?;
    let folders = graph_folders(&repo, root)?;
    let p = plan::plan(&source).map_err(plan_error)?;
    check_inside(&p, &folders)?;
    let hash = p.hash();
    let folder = apply::folder_root(&repo)?.join(apply::short(&hash));
    fs::create_dir_all(&folder).map_err(|e| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("creating {}: {e}", folder.display()),
        )
    })?;
    store_plan(&folder.join("plan.json"), &p, &hash)?;
    write_patch(&repo, &p, &folder)?;
    Ok(Report::ok(data(&p, &hash, "planned", Some(&folder), None)))
}

fn plan_error(e: plan::PlanError) -> GraphError {
    GraphError::failure(Code::MigrateUnsupported, e.message).at(e.path, None)
}

/// Every change inside the graph lies in one of its folders.
fn check_inside(p: &Plan, folders: &[(String, PathBuf)]) -> Result<(), GraphError> {
    if let Some(f) = p
        .files
        .iter()
        .find(|f| !folders.iter().any(|(rel, _)| f.path.starts_with(rel)))
    {
        return Err(GraphError::failure(
            Code::MigrateUnsupported,
            format!("{} lies outside the graph's folders", f.path),
        ));
    }
    Ok(())
}

/// Writes the `--rewrite-refs` patch as one unified diff.
fn write_patch(repo: &Repo, p: &Plan, folder: &Path) -> Result<(), GraphError> {
    if p.patch.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for f in &p.patch {
        let old = fs::read(repo.top.join(&f.path)).unwrap_or_default();
        let new = f.content.as_deref().unwrap_or_default();
        text.push_str(&gitops::diff(&repo.top, &f.path, &old, new.as_bytes()).map_err(git_error)?);
    }
    write_atomic(&folder.join("rewrite-refs.patch"), text.as_bytes())
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("writing the patch: {e}")))
}

fn store_path(repo: &Repo) -> Result<PathBuf, GraphError> {
    mdkg_coord_sqlite::git::store_path(&repo.top).map_err(git_error)
}

fn apply_plan(
    call: &Call,
    hash: &str,
    rewrite_refs: bool,
    history: Option<plan::History>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<MigrateData>, GraphError> {
    let root = call.folder();
    let repo = open_repo(call, root)?;
    let root_dir = apply::folder_root(&repo)?;
    let _lock = apply::lock(&root_dir)?;
    let folder = root_dir.join(apply::short(hash));
    let journal = Journal::load(&root_dir)?;
    let unfinished = journal
        .as_ref()
        .filter(|j| !matches!(j.stage, Stage::Done | Stage::RolledBack));
    let (p, mut journal) = match unfinished {
        // A rollback that stopped finishes as a rollback, never as an apply.
        Some(j) if j.stage == Stage::RollingBack => {
            return Err(GraphError::conflict(
                Code::MigrateInProgress,
                format!("the migration with plan {} is being rolled back", j.plan),
            )
            .with_hint("finish undoing it with `migrate --rollback`, then plan again"));
        }
        Some(j) if j.plan != hash => {
            return Err(GraphError::conflict(
                Code::MigrateInProgress,
                format!(
                    "the migration with plan {} stopped at {}",
                    j.plan,
                    j.stage.as_str()
                ),
            )
            .with_hint(format!(
                "finish it with `migrate --apply {}`, or undo it with `migrate --rollback`",
                j.plan
            )));
        }
        Some(j) => {
            if rewrite_refs != j.rewrite_refs {
                return Err(GraphError::usage(
                    Code::UsageInvalidArguments,
                    "finish the migration with the same --rewrite-refs choice it started with",
                ));
            }
            let p = load_plan(&folder.join("plan.json"), hash)?;
            resumable(&p)?;
            (p, j.clone())
        }
        None => {
            if let Some(j) = &journal
                && j.stage == Stage::Done
                && j.plan == hash
            {
                let p = load_plan(&folder.join("plan.json"), hash)?;
                return Ok(Report::ok(data(&p, hash, "done", Some(&folder), Some(j))));
            }
            let (_, source) = source_for(call, history)?;
            let graph_folders = graph_folders(&repo, root)?;
            let p = plan::plan(&source).map_err(plan_error)?;
            check_inside(&p, &graph_folders)?;
            let now = p.hash();
            if now != hash {
                return Err(GraphError::conflict(
                    Code::MigratePlanMismatch,
                    format!(
                        "the graph's plan is {now}, not the one given (work history: {})",
                        p.history.as_str()
                    ),
                )
                .with_hint(
                    "run `migrate --dry-run` again and review the new plan; a plan made \
                     with --work-history needs the same option on --apply",
                ));
            }
            // Staged changes git status doesn't show (a submodule pointer,
            // with submodules ignored) would be dropped by the index reset
            // after the commit: the index must be exactly the base's tree.
            let index = gitops::index_tree(&repo.top).map_err(git_error)?;
            if index != gitops::tree_of(&repo.top, &p.base).map_err(git_error)? {
                return Err(GraphError::conflict(
                    Code::MigrateDirty,
                    "git's index holds staged changes (a submodule pointer counts)",
                )
                .with_hint("commit or unstage them (git restore --staged <path>) first"));
            }
            let dirty = gitops::dirty(&repo.top).map_err(git_error)?;
            if !dirty.is_empty() {
                let shown: Vec<&str> = dirty.iter().take(5).map(String::as_str).collect();
                return Err(GraphError::conflict(
                    Code::MigrateDirty,
                    format!("the worktree has uncommitted changes: {}", shown.join(", ")),
                )
                .with_hint("commit or stash them first: the migration commits the whole graph"));
            }
            // The records go to the coordinator store, and history leaves
            // git only once they're there: a store this build can't open
            // (or upgrade) stops the migration before anything changes.
            if !p.records.is_empty() {
                open_store(call, &repo, notices).map_err(|e| {
                    let mut e = e;
                    e.diagnostic.hint = Some(
                        "the migration's log records go to the coordinator store; run it \
                         with a build that can open the store (an installed mdkg, or \
                         --allow-store-upgrade on a scratch copy)"
                            .into(),
                    );
                    e
                })?;
            }
            fs::create_dir_all(&folder).map_err(|e| {
                GraphError::failure(
                    Code::IoWriteFailed,
                    format!("creating {}: {e}", folder.display()),
                )
            })?;
            // Each folder's new graph is built one level down, in a root of
            // its own beside it (`.mdkg.migrate-<plan>/.mdkg`).
            let mut folders: Vec<apply::Folder> = graph_folders
                .iter()
                .map(|(rel_prefix, graph_dir)| apply::Folder {
                    graph_dir: graph_dir.clone(),
                    rel_prefix: rel_prefix.clone(),
                    staging: apply::staging_for(graph_dir, hash),
                    inventory: None,
                })
                .collect();
            let first = folders.remove(0);
            let mut j = Journal {
                plan: hash.to_string(),
                base: p.base.clone(),
                commit: None,
                graph_dir: first.graph_dir,
                rel_prefix: first.rel_prefix,
                staging: first.staging,
                folder: folder.clone(),
                snapshot: None,
                tag: None,
                tag_created: false,
                rewrite_refs,
                inventory: None,
                extra: folders,
                rejecting: false,
                kept: Vec::new(),
                stage: Stage::Started,
            };
            // An earlier attempt's copies (rolled back since) are of older
            // folders: this attempt takes its own.
            let mut stale = Vec::new();
            for (i, f) in j.folders().iter().enumerate() {
                stale.push(j.copy_of(i));
                stale.push(partial_of(&j.copy_of(i)));
                stale.push(
                    f.staging
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_default(),
                );
            }
            for stale in stale {
                if fs::symlink_metadata(&stale).is_ok() {
                    fs::remove_dir_all(&stale).map_err(|e| {
                        GraphError::failure(
                            Code::IoWriteFailed,
                            format!("clearing {}: {e}", stale.display()),
                        )
                    })?;
                }
            }
            store_plan(&folder.join("plan.json"), &p, hash)?;
            write_patch(&repo, &p, &folder)?;
            j.stage = Stage::Started;
            j.save(&root_dir)?;
            (p, j)
        }
    };
    let store = store_path(&repo)?;
    let mut sink = StoreImport {
        call,
        repo: &repo,
        notices,
    };
    let faults = &call.inputs.migration_faults;
    let mut hook = |stage: Stage| {
        faults.crash_if(faults.after_stage.as_deref() == Some(stage.as_str()));
        Ok(())
    };
    let mut ctx = Ctx {
        repo: &repo,
        plan: &p,
        store,
        sink: &mut sink,
        after_stage: &mut hook,
        faults,
        lease_ttl_ms: call.clock().lease_ttl_ms,
    };
    apply::advance(&mut ctx, &root_dir, &mut journal)?;
    Ok(Report::ok(data(
        &p,
        hash,
        journal.stage.as_str(),
        Some(&folder),
        Some(&journal),
    )))
}

fn rollback(
    call: &Call,
    force: bool,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<MigrateData>, GraphError> {
    let repo = open_repo(call, call.folder())?;
    let root_dir = apply::folder_root(&repo)?;
    let _lock = apply::lock(&root_dir)?;
    let Some(mut journal) = Journal::load(&root_dir)? else {
        return Err(GraphError::not_found(
            Code::MigrateNotMigrated,
            "this worktree has no migration to roll back",
        ));
    };
    let p = load_plan(&journal.folder.join("plan.json"), &journal.plan)?;
    let store = store_path(&repo)?;
    let mut sink = StoreImport {
        call,
        repo: &repo,
        notices,
    };
    let faults = &call.inputs.migration_faults;
    let mut hook = |stage: Stage| {
        faults.crash_if(faults.after_stage.as_deref() == Some(stage.as_str()));
        Ok(())
    };
    let mut ctx = Ctx {
        repo: &repo,
        plan: &p,
        store,
        sink: &mut sink,
        after_stage: &mut hook,
        faults,
        lease_ttl_ms: call.clock().lease_ttl_ms,
    };
    apply::roll_back(&mut ctx, &root_dir, &mut journal, force)?;
    let hash = journal.plan.clone();
    Ok(Report::ok(data(
        &p,
        &hash,
        journal.stage.as_str(),
        Some(&journal.folder),
        Some(&journal),
    )))
}

fn status(call: &Call) -> Result<Report<MigrateData>, GraphError> {
    let repo = open_repo(call, call.folder())?;
    let root_dir = apply::folder_root(&repo)?;
    let Some(journal) = Journal::load(&root_dir)? else {
        return Err(GraphError::not_found(
            Code::MigrateNotMigrated,
            "this worktree has no migration",
        )
        .with_hint("start with `migrate --dry-run`"));
    };
    let p = load_plan(&journal.folder.join("plan.json"), &journal.plan)?;
    let mut report = Report::ok(data(
        &p,
        &journal.plan,
        journal.stage.as_str(),
        Some(&journal.folder),
        Some(&journal),
    ));
    if !matches!(journal.stage, Stage::Done | Stage::RolledBack) {
        report.diagnostics.push(
            Diagnostic::warning(
                Code::MigrateInProgress,
                format!("the migration stopped at {}", journal.stage.as_str()),
            )
            .with_hint(format!(
                "finish it with `migrate --apply {}`, or undo it with `migrate --rollback`",
                journal.plan
            )),
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unfinished_plan_made_against_main_is_not_carried_on() {
        let mut p =
            plan::plan(&plan::tests::source(vec![plan::tests::task(1, "", "")])).expect("plan");
        assert!(resumable(&p).is_ok());
        p.against = Some(against::Against {
            reference: "refs/heads/main".into(),
            tip: "a".into(),
            migration: "b".into(),
            fork: "c".into(),
            adopted: 0,
            added: 0,
            shared: 0,
            work_history: plan::History::Store,
            explicit: false,
            replayed: 0,
        });
        let e = resumable(&p).expect_err("refused");
        assert_eq!(e.diagnostic.code, Code::MigrateUnsupported);
        assert!(
            e.diagnostic
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("migrate --rollback")),
            "{:?}",
            e.diagnostic.hint
        );
    }
}
