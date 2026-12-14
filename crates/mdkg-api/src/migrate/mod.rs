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

// Migrating a branch against an already-migrated main: cut from 0.7.1. Only
// `migrated_main_of` is used.
#[allow(dead_code)]
mod against;
mod apply;
mod archives;
mod checkout;
mod classify;
mod gather;
mod gitops;
mod mint;
mod plan;
mod records;
mod restore;
mod rewrite;
mod verify;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::migration_fs::{partial_of, remove_owned_tree, write_atomic_private};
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
    /// A source folder (its absolute path) whose copy keeps 0700 when the
    /// apply builds a new graph folder, so the mode check fails.
    pub skip_mode: Option<String>,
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
    #[serde(default)]
    plan_out: Option<PathBuf>,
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
    in_checkout_read_only(call, |_| {
        if !req.restore_history {
            return dry_run(call, req.work_history, req.plan_out.as_deref());
        }
        if req.plan_out.is_some() {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "restore-history conflicts with plan-out",
            ));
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
    let preflight = || {
        if req.restore_history {
            return Ok(());
        }
        checkout::roots_preflight(call, |repo, root_dir| {
            apply_roots_preflight(repo, call.folder(), root_dir, &req.apply)
        })
    };
    in_checkout(call, preflight, |notices| {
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
    in_checkout(
        call,
        || checkout::roots_preflight(call, rollback_roots_preflight),
        |notices| rollback(call, req.force, notices),
    )
}

pub(crate) fn status_op(call: &Call, _: &StatusRequest) -> Report<MigrateData> {
    in_checkout_read_only(call, |_| status(call))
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

/// Runs `preflight`, then `run` under the graph writers' lock
/// ([`checkout::prepare`]): a graph root this user can't write is refused
/// before that lock is taken or a crashed writer's journal is recovered.
fn in_checkout(
    call: &Call,
    preflight: impl FnOnce() -> Result<(), GraphError>,
    run: impl FnOnce(&mut Vec<Diagnostic>) -> Result<Report<MigrateData>, GraphError>,
) -> Report<MigrateData> {
    let mut notices = Vec::new();
    let result = preflight()
        .and_then(|()| checkout::prepare(call))
        .and_then(|_writer| run(&mut notices));
    let mut report = result.unwrap_or_else(crate::op::failed);
    for notice in notices {
        if !report.diagnostics.contains(&notice) {
            report.diagnostics.push(notice);
        }
    }
    report
}

fn in_checkout_read_only(
    call: &Call,
    run: impl FnOnce(&mut Vec<Diagnostic>) -> Result<Report<MigrateData>, GraphError>,
) -> Report<MigrateData> {
    let mut notices = Vec::new();
    let result = checkout::prepare_read_only(call).and_then(|pending| {
        if let Some(msg) = pending {
            notices.push(Diagnostic::warning(Code::GraphCheckoutDirty, msg));
        }
        run(&mut notices)
    });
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

/// Summary-only view of a stored `plan.json`: ignores `contents` completely
/// so non-JSON-number overflows (e.g. `1e400`) or damaged content tables never
/// prevent `--rollback` or `--status` from loading the hashed plan summary.
#[derive(Debug, Deserialize)]
struct StoredPlanOnly {
    hash: String,
    plan: Plan,
}

/// Separate best-effort view of `contents` in `plan.json` for body integrity
/// diagnostics during `--status` and `--apply` resume.
#[derive(Debug, Deserialize)]
struct StoredPlanContents {
    #[serde(default)]
    contents: Option<serde_json::Value>,
}

/// Sorts plan outputs and records destination `validate` warnings for active
/// task bodies that lack 0.7 required sections.
pub(super) fn finalize_plan_outputs(
    files: &mut [FileChange],
    patch: &mut [FileChange],
    warnings: &mut Vec<PlanWarning>,
) {
    files.sort_by(|a, b| a.path.cmp(&b.path));
    patch.sort_by(|a, b| a.path.cmp(&b.path));
    for file in files.iter() {
        if file.action != Action::Write || !file.path.ends_with(".md") {
            continue;
        }
        let Some(content) = file.content.as_deref() else {
            continue;
        };
        let findings = mdkg_graph::validate::task_body_diagnostics(content, &file.path);
        if findings.is_empty() {
            continue;
        }
        let details: Vec<&str> = findings.iter().map(|d| d.message.as_str()).collect();
        warnings.push(PlanWarning {
            code: "migrate.task_validation".into(),
            path: Some(file.path.clone()),
            message: format!(
                "{}: destination `validate` will report {} error(s) ({}); add `# Requirements` \
                 (`- R1: ... shall ...`), `# Out of scope`, and `# Done when`, move the task to \
                 `backlog` or `done`, or after applying emit a baseline with \
                 `validate --emit-baseline <COMMIT>`, review and commit it, then run \
                 `validate --legacy`",
                file.path,
                findings.len(),
                details.join("; ")
            ),
        });
    }
    warnings.sort();
}

fn encode_stored_plan(p: &Plan, hash: &str) -> Vec<u8> {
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
    serde_json::to_vec(&stored).unwrap_or_default()
}

fn store_plan(path: &Path, p: &Plan, hash: &str) -> Result<(), GraphError> {
    let bytes = encode_stored_plan(p, hash);
    write_atomic_private(path, &bytes)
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

/// Loads a stored plan, validating its stored and recomputed summary hashes
/// (`stored.hash == hash` and `plan.hash() == hash`) and recording any
/// missing, malformed, unexpected, or corrupt forward write bodies without
/// failing. Used by `--rollback` (which recovers from summary, journal, and
/// backups) and `--status` (which reports body damage as warnings).
fn load_plan_summary(path: &Path, hash: &str) -> Result<(Plan, Vec<String>), GraphError> {
    let bad = |why: String| {
        GraphError::failure(
            Code::MigrateStepFailed,
            format!("the stored plan {} {why}", path.display()),
        )
    };
    let bytes = crate::migration_fs::read_regular_no_follow(path)
        .map_err(|e| bad(format!("can't be read: {e}")))?;
    let stored: StoredPlanOnly =
        serde_json::from_slice(&bytes).map_err(|e| bad(format!("can't be read: {e}")))?;
    if stored.hash != hash {
        return Err(bad("doesn't match its hash".into()));
    }
    let mut p = stored.plan;
    if p.hash() != hash {
        return Err(bad("doesn't match its hash".into()));
    }
    let mut body_issues = Vec::new();
    let has_writes = p
        .files
        .iter()
        .chain(&p.patch)
        .any(|f| f.action == Action::Write);
    let contents_map = match serde_json::from_slice::<StoredPlanContents>(&bytes) {
        Ok(StoredPlanContents {
            contents: Some(serde_json::Value::Object(map)),
        }) => Some(map),
        Ok(StoredPlanContents { contents: None }) => {
            if has_writes {
                body_issues.push("missing stored contents table".into());
            }
            None
        }
        Ok(StoredPlanContents { contents: Some(_) }) => {
            if has_writes {
                body_issues.push("stored contents table is not a JSON object".into());
            }
            None
        }
        Err(e) => {
            body_issues.push(format!("stored contents table could not be parsed: {e}"));
            None
        }
    };
    let mut expected_keys = std::collections::BTreeSet::new();
    for f in p.files.iter_mut().chain(p.patch.iter_mut()) {
        let entry = contents_map.as_ref().and_then(|map| map.get(&f.path));
        match f.action {
            Action::Write => {
                expected_keys.insert(f.path.clone());
                match entry {
                    Some(serde_json::Value::String(text)) => match f.after.as_deref() {
                        None => {
                            f.content = None;
                            body_issues.push(format!("missing recorded digest for {}", f.path));
                        }
                        Some(expected) => {
                            let actual = mdkg_format::Digest::of_bytes(text.as_bytes()).to_string();
                            if actual != expected {
                                f.content = None;
                                body_issues.push(format!(
                                    "stored content for {} doesn't match its recorded digest",
                                    f.path
                                ));
                            } else {
                                f.content = Some(text.clone());
                            }
                        }
                    },
                    Some(_) => {
                        f.content = None;
                        body_issues.push(format!("stored content for {} is not a string", f.path));
                    }
                    None => {
                        f.content = None;
                        if contents_map.is_some() {
                            body_issues.push(format!("missing stored content for {}", f.path));
                        }
                    }
                }
            }
            Action::Delete => {
                f.content = None;
                if f.after.is_some() {
                    body_issues.push(format!("unexpected after digest for deleted {}", f.path));
                }
                if entry.is_some() {
                    body_issues.push(format!("unexpected content for deleted {}", f.path));
                }
            }
        }
    }
    if let Some(map) = &contents_map
        && let Some(extra) = map.keys().find(|k| !expected_keys.contains(*k))
    {
        body_issues.push(format!("unexpected extra content for {extra}"));
    }
    Ok((p, body_issues))
}

/// Loads a stored plan for `--apply` resume or `Stage::Done` reapply,
/// requiring every forward write body to be present, match its recorded
/// `after` digest, carry no delete or extra payloads, and re-hash to `hash`.
fn load_plan_for_apply(path: &Path, hash: &str) -> Result<Plan, GraphError> {
    let bad = |why: String| {
        GraphError::failure(
            Code::MigrateStepFailed,
            format!("the stored plan {} {why}", path.display()),
        )
    };
    let (p, body_issues) = load_plan_summary(path, hash)?;
    if let Some(issue) = body_issues.first() {
        return Err(bad(format!("has {issue}")));
    }
    p.verify_contents().map_err(&bad)?;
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
        patch_file: (!p.patch.is_empty())
            .then(|| file("rewrite-refs.patch"))
            .flatten(),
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
        apply::refuse_links(&dir, rel)?;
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

fn dry_run(
    call: &Call,
    history: Option<plan::History>,
    plan_out: Option<&Path>,
) -> Result<Report<MigrateData>, GraphError> {
    let root = call.folder();
    let (repo, source) = source_for(call, history)?;
    let folders = graph_folders(&repo, root)?;
    let p = plan::plan(&source).map_err(plan_error)?;
    check_inside(&p, &folders)?;
    let hash = p.hash();
    if let Some(folder) = plan_out {
        let export_dir = export_plan_out(&repo, &p, &hash, folder)?;
        return Ok(Report::ok(data(
            &p,
            &hash,
            "planned",
            Some(&export_dir),
            None,
        )));
    }
    Ok(Report::ok(data(&p, &hash, "planned", None, None)))
}

/// Splits `abs_parent` into its longest existing canonical ancestor and the
/// missing trailing normal path components without touching the filesystem.
fn split_existing_parent(
    abs_parent: &Path,
    folder: &Path,
) -> Result<(PathBuf, Vec<std::ffi::OsString>), GraphError> {
    let mut tail = Vec::new();
    let mut cur = abs_parent;
    loop {
        match fs::canonicalize(cur) {
            Ok(base) => {
                tail.reverse();
                return Ok((base, tail));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(last) = cur.components().next_back() else {
                    return Err(GraphError::failure(
                        Code::IoWriteFailed,
                        format!("resolving {}: {e}", abs_parent.display()),
                    ));
                };
                match last {
                    std::path::Component::Normal(seg) => tail.push(seg.to_os_string()),
                    std::path::Component::CurDir => {}
                    _ => {
                        return Err(GraphError::usage(
                            Code::UsageInvalidArguments,
                            format!(
                                "--plan-out {} cannot traverse '..' through non-existent parents",
                                folder.display()
                            ),
                        ));
                    }
                }
                let Some(parent) = cur.parent() else {
                    return Err(GraphError::failure(
                        Code::IoWriteFailed,
                        format!("resolving {}: {e}", abs_parent.display()),
                    ));
                };
                cur = parent;
            }
            Err(e) => {
                return Err(GraphError::failure(
                    Code::IoWriteFailed,
                    format!("resolving {}: {e}", abs_parent.display()),
                ));
            }
        }
    }
}

/// Walks from `/` through every component of `abs_parent` via `openat` with
/// `O_NOFOLLOW | O_DIRECTORY` (creating missing tail components with `mkdirat`)
/// and verifies at every step that neither the parent chain nor the target lies
/// inside the repository checkout.
fn open_export_parent_fd(
    repo: &Repo,
    abs_parent: &Path,
    leaf: &std::ffi::OsStr,
    folder: &Path,
) -> Result<(rustix::fd::OwnedFd, PathBuf), GraphError> {
    use rustix::fs::{Mode, OFlags};

    let outside_err = || {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "--plan-out {} must lie outside the repository checkout",
                folder.display()
            ),
        )
    };
    let symlink_err = || {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!("--plan-out refuses symbolic link {}", folder.display()),
        )
    };
    let repo_top = fs::canonicalize(&repo.top).ok();
    let repo_top_id = rustix::fs::stat(&repo.top)
        .ok()
        .map(|s| (s.st_dev, s.st_ino));
    let (canon_base, missing_tail) = split_existing_parent(abs_parent, folder)?;
    let mut planned = canon_base.clone();
    for seg in &missing_tail {
        planned.push(seg);
    }
    let target = planned.join(leaf);
    if let Some(top) = &repo_top
        && (planned == *top
            || planned.starts_with(top)
            || target == *top
            || target.starts_with(top))
    {
        return Err(outside_err());
    }
    let check_not_repo = |fd: &rustix::fd::OwnedFd| -> Result<(), GraphError> {
        let Some(top_id) = repo_top_id else {
            return Ok(());
        };
        let stat = rustix::fs::fstat(fd).map_err(|e| {
            GraphError::failure(
                Code::IoWriteFailed,
                format!("checking {}: {e}", folder.display()),
            )
        })?;
        if (stat.st_dev, stat.st_ino) == top_id {
            return Err(outside_err());
        }
        Ok(())
    };
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let walk_from_root = || -> Result<rustix::fd::OwnedFd, rustix::io::Errno> {
        let mut fd = rustix::fs::open(
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        for comp in canon_base.components() {
            let std::path::Component::Normal(seg) = comp else {
                continue;
            };
            fd = rustix::fs::openat(&fd, seg, dir_flags, Mode::empty())?;
            if let Some(top_id) = repo_top_id {
                let stat = rustix::fs::fstat(&fd)?;
                if (stat.st_dev, stat.st_ino) == top_id {
                    return Err(rustix::io::Errno::XDEV);
                }
            }
        }
        Ok(fd)
    };
    let mut cur_fd = match walk_from_root() {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => return Err(symlink_err()),
        Err(rustix::io::Errno::XDEV) => return Err(outside_err()),
        // Restricted sandboxes (e.g. macOS Seatbelt) may deny opening `/` or
        // system parent directories like `/private/var/folders` while still
        // permitting opening the canonical existing base directly.
        Err(rustix::io::Errno::PERM | rustix::io::Errno::ACCESS) => {
            let fd = rustix::fs::open(&canon_base, dir_flags, Mode::empty()).map_err(|e| {
                if e == rustix::io::Errno::LOOP {
                    symlink_err()
                } else {
                    GraphError::failure(
                        Code::IoWriteFailed,
                        format!("opening {}: {e}", canon_base.display()),
                    )
                }
            })?;
            check_not_repo(&fd)?;
            fd
        }
        Err(e) => {
            return Err(GraphError::failure(
                Code::IoWriteFailed,
                format!("opening {}: {e}", canon_base.display()),
            ));
        }
    };
    check_not_repo(&cur_fd)?;
    for seg in &missing_tail {
        cur_fd = match rustix::fs::openat(&cur_fd, seg, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => {
                match rustix::fs::mkdirat(&cur_fd, seg, Mode::from_raw_mode(0o700)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(e) => {
                        return Err(GraphError::failure(
                            Code::IoWriteFailed,
                            format!("creating {}: {e}", planned.display()),
                        ));
                    }
                }
                rustix::fs::openat(&cur_fd, seg, dir_flags, Mode::empty()).map_err(|e| {
                    if e == rustix::io::Errno::LOOP {
                        symlink_err()
                    } else {
                        GraphError::failure(
                            Code::IoWriteFailed,
                            format!("opening {}: {e}", planned.display()),
                        )
                    }
                })?
            }
            Err(rustix::io::Errno::LOOP) => return Err(symlink_err()),
            Err(e) => {
                return Err(GraphError::failure(
                    Code::IoWriteFailed,
                    format!("opening {}: {e}", planned.display()),
                ));
            }
        };
        check_not_repo(&cur_fd)?;
    }
    Ok((cur_fd, target))
}

/// Atomically exports `plan.json` and any `rewrite-refs.patch` into `folder`:
/// verifies outside-checkout containment before creating any parent directory,
/// walks and holds the parent open by file descriptor (`O_NOFOLLOW`), stages
/// both artifacts via descriptor-relative syscalls (`mkdirat`/`openat`/`unlinkat`),
/// and publishes them atomically with `renameat`.
fn export_plan_out(
    repo: &Repo,
    p: &Plan,
    hash: &str,
    folder: &Path,
) -> Result<PathBuf, GraphError> {
    use rustix::fs::{AtFlags, FileType};

    let reject_symlink = |p: &Path| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!("--plan-out refuses symbolic link {}", p.display()),
        )
    };
    let abs = if folder.is_absolute() {
        folder.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| {
                GraphError::failure(
                    Code::IoReadFailed,
                    format!("resolving current directory: {e}"),
                )
            })?
            .join(folder)
    };
    let Some(leaf) = abs.file_name().map(std::ffi::OsStr::to_os_string) else {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("--plan-out {} must name a directory leaf", folder.display()),
        ));
    };
    let Some(parent) = abs.parent() else {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "--plan-out {} must have a parent directory",
                folder.display()
            ),
        ));
    };
    if let Ok(meta) = fs::symlink_metadata(&abs)
        && meta.file_type().is_symlink()
    {
        return Err(reject_symlink(folder));
    }
    let repo_top_id = rustix::fs::stat(&repo.top)
        .ok()
        .map(|s| (s.st_dev, s.st_ino));
    let (parent_fd, target) = open_export_parent_fd(repo, parent, &leaf, folder)?;
    match rustix::fs::statat(&parent_fd, &leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            if repo_top_id == Some((stat.st_dev, stat.st_ino)) {
                return Err(GraphError::usage(
                    Code::UsageInvalidArguments,
                    format!(
                        "--plan-out {} must lie outside the repository checkout",
                        folder.display()
                    ),
                ));
            }
            let kind = FileType::from_raw_mode(stat.st_mode);
            if kind == FileType::Symlink {
                return Err(reject_symlink(folder));
            }
            if kind != FileType::Directory {
                return Err(GraphError::usage(
                    Code::UsageInvalidArguments,
                    format!("--plan-out {} is not a directory", folder.display()),
                ));
            }
        }
        Err(rustix::io::Errno::NOENT) => {}
        Err(e) => {
            return Err(GraphError::failure(
                Code::IoWriteFailed,
                format!("checking {}: {e}", target.display()),
            ));
        }
    }
    publish_plan_out_stage(&parent_fd, &leaf, &target, folder, repo, p, hash)?;
    Ok(target)
}

fn publish_plan_out_stage(
    parent_fd: &rustix::fd::OwnedFd,
    leaf: &std::ffi::OsStr,
    target: &Path,
    folder: &Path,
    repo: &Repo,
    p: &Plan,
    hash: &str,
) -> Result<(), GraphError> {
    use rustix::fd::OwnedFd;
    use rustix::fs::{AtFlags, Mode, OFlags};
    use std::io::Write as _;

    let reject_not_empty = || {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "--plan-out {} must be a fresh or empty directory",
                folder.display()
            ),
        )
        .with_hint(
            "pass a new empty directory outside the checkout so plan.json and \
             rewrite-refs.patch are never mixed across runs",
        )
    };
    let stage_name = format!(
        ".mdkg-plan-out-stage-{}-{}",
        std::process::id(),
        mdkg_format::Uuid7::now()
    );
    rustix::fs::mkdirat(parent_fd, &stage_name, Mode::from_raw_mode(0o700)).map_err(|e| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("creating staging dir {stage_name}: {e}"),
        )
    })?;
    let stage_fd = rustix::fs::openat(
        parent_fd,
        &stage_name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        let _ = rustix::fs::unlinkat(parent_fd, &stage_name, AtFlags::REMOVEDIR);
        GraphError::failure(
            Code::IoWriteFailed,
            format!("opening staging dir {stage_name}: {e}"),
        )
    })?;
    struct StageGuard<'a> {
        parent_fd: &'a OwnedFd,
        stage_fd: OwnedFd,
        stage_name: String,
        files: Vec<&'static str>,
        published: bool,
    }
    impl Drop for StageGuard<'_> {
        fn drop(&mut self) {
            if !self.published {
                for name in &self.files {
                    let _ = rustix::fs::unlinkat(&self.stage_fd, *name, AtFlags::empty());
                }
                let _ = rustix::fs::unlinkat(self.parent_fd, &self.stage_name, AtFlags::REMOVEDIR);
            }
        }
    }
    let mut guard = StageGuard {
        parent_fd,
        stage_fd,
        stage_name,
        files: Vec::new(),
        published: false,
    };
    let write_staged = |guard: &mut StageGuard<'_>,
                        name: &'static str,
                        bytes: &[u8]|
     -> Result<(), GraphError> {
        let fd = rustix::fs::openat(
            &guard.stage_fd,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("creating {name}: {e}")))?;
        guard.files.push(name);
        let mut file = fs::File::from(fd);
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("writing {name}: {e}")))
    };
    let plan_bytes = encode_stored_plan(p, hash);
    write_staged(&mut guard, "plan.json", &plan_bytes)?;
    if let Some(patch_bytes) = build_patch_bytes(repo, p)? {
        write_staged(&mut guard, "rewrite-refs.patch", &patch_bytes)?;
    }
    let _ = rustix::fs::fsync(&guard.stage_fd);
    // Atomic descriptor-relative publish: claims `leaf` inside `parent_fd`
    // only if absent or still empty; fails with ENOTEMPTY / EEXIST / ENOTDIR
    // if a concurrent exporter populated it or swapped it for a symlink/file.
    rustix::fs::renameat(guard.parent_fd, &guard.stage_name, guard.parent_fd, leaf).map_err(
        |e| {
            if matches!(e, rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) {
                reject_not_empty()
            } else {
                GraphError::failure(
                    Code::IoWriteFailed,
                    format!("publishing --plan-out {}: {e}", target.display()),
                )
            }
        },
    )?;
    guard.published = true;
    let _ = rustix::fs::fsync(parent_fd);
    Ok(())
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

/// Builds the `--rewrite-refs` patch as one unified diff, verifying each
/// source file still matches the plan's recorded `before` digest.
fn build_patch_bytes(repo: &Repo, p: &Plan) -> Result<Option<Vec<u8>>, GraphError> {
    if p.patch.is_empty() {
        return Ok(None);
    }
    let mut text = String::new();
    for f in &p.patch {
        let old = fs::read(repo.top.join(&f.path)).map_err(|e| {
            GraphError::failure(
                Code::IoReadFailed,
                format!("reading {} for rewrite-refs patch: {e}", f.path),
            )
        })?;
        if f.before.is_empty() {
            return Err(GraphError::failure(
                Code::MigrateStepFailed,
                format!("plan is missing recorded preimage digest for {}", f.path),
            ));
        }
        let actual_before = mdkg_format::Digest::of_bytes(&old).to_string();
        if actual_before != f.before {
            return Err(GraphError::conflict(
                Code::MigratePlanMismatch,
                format!(
                    "{} changed since planning (expected {}, got {actual_before})",
                    f.path, f.before
                ),
            ));
        }
        let Some(new) = f.content.as_deref() else {
            return Err(GraphError::failure(
                Code::MigrateStepFailed,
                format!("plan is missing stored content for {}", f.path),
            ));
        };
        text.push_str(&gitops::diff(&repo.top, &f.path, &old, new.as_bytes()).map_err(git_error)?);
    }
    Ok(Some(text.into_bytes()))
}

/// Writes the `--rewrite-refs` patch as one unified diff, verifying each
/// source file still matches the plan's recorded `before` digest.
fn write_patch(repo: &Repo, p: &Plan, folder: &Path) -> Result<(), GraphError> {
    let Some(bytes) = build_patch_bytes(repo, p)? else {
        return Ok(());
    };
    write_atomic_private(&folder.join("rewrite-refs.patch"), &bytes)
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, format!("writing the patch: {e}")))
}

fn store_path(repo: &Repo) -> Result<PathBuf, GraphError> {
    mdkg_coord_sqlite::git::store_path(&repo.top).map_err(git_error)
}

/// The graph roots an apply of `hash` would move, checked before its lock
/// is taken, so a refusal makes nothing at all (no migration folder, no
/// lock): a resumed migration's journaled folders, or a new one's graph
/// folders. Read only. Anything else (a journal that can't be read or
/// verified, another plan's migration, a finished one) is left to the
/// checks under the lock, which also check the roots again.
fn apply_roots_preflight(
    repo: &Repo,
    root: &Path,
    root_dir: &Path,
    hash: &str,
) -> Result<(), GraphError> {
    match Journal::load(root_dir) {
        Ok(Some(j)) if !matches!(j.stage, Stage::Done | Stage::RolledBack) => {
            if j.stage == Stage::RollingBack
                || j.plan != hash
                || !journal_verified(repo, root_dir, &j)
            {
                return Ok(());
            }
            apply::roots_writable(j.folders().iter().map(|f| f.graph_dir.as_path()))
        }
        Ok(Some(j)) if j.stage == Stage::Done && j.plan == hash => Ok(()),
        Ok(_) => match graph_folders(repo, root) {
            Ok(folders) => apply::roots_writable(folders.iter().map(|(_, dir)| dir.as_path())),
            // Reported under the lock.
            Err(_) => Ok(()),
        },
        Err(_) => Ok(()),
    }
}

fn nothing_to_roll_back() -> GraphError {
    GraphError::not_found(
        Code::MigrateNotMigrated,
        "this worktree has no migration to roll back",
    )
}

/// [`apply_roots_preflight`] for a rollback: the roots a rollback of the
/// journaled migration would move, checked before its lock is taken.
fn rollback_roots_preflight(repo: &Repo, root_dir: &Path) -> Result<(), GraphError> {
    match Journal::load(root_dir) {
        Ok(Some(j)) if j.stage != Stage::RolledBack && journal_verified(repo, root_dir, &j) => {
            let roots = apply::rollback_roots(&j);
            apply::roots_writable(roots.iter().map(PathBuf::as_path))
        }
        _ => Ok(()),
    }
}

/// Whether the journal's folder and every graph and staging path in it
/// are the ones derived from this worktree, so a preflight names only
/// those (the locked path verifies them again, and refuses any other).
fn journal_verified(repo: &Repo, root_dir: &Path, j: &Journal) -> bool {
    verify::verify_journal_folder(&repo.top, root_dir, j).is_ok()
        && j.folders()
            .iter()
            .all(|f| verify::verify_staging_path(&repo.top, &j.plan, f).is_ok())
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
    verify::verify_migration_root(&repo.top, &root_dir)?;
    // A graph root its owner can't write is refused before the lock (or
    // anything else) is made, and again under it below.
    apply_roots_preflight(&repo, root, &root_dir, hash)?;
    let _lock = apply::lock(&root_dir)?;
    let journal = Journal::load(&root_dir)?;
    let unfinished = journal
        .as_ref()
        .filter(|j| !matches!(j.stage, Stage::Done | Stage::RolledBack));
    let (p, mut journal, folder) = match unfinished {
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
            let folder = verify::verify_journal_folder(&repo.top, &root_dir, j)?;
            let p = load_plan_for_apply(&folder.join("plan.json"), hash)?;
            resumable(&p)?;
            apply::roots_writable(j.folders().iter().map(|f| f.graph_dir.as_path()))?;
            (p, j.clone(), folder)
        }
        None => {
            if let Some(j) = &journal
                && j.stage == Stage::Done
                && j.plan == hash
            {
                let folder = verify::verify_journal_folder(&repo.top, &root_dir, j)?;
                let p = load_plan_for_apply(&folder.join("plan.json"), hash)?;
                let store = store_path(&repo)?;
                verify::verify_journal_paths(&repo.top, &root_dir, &store, &p, j)?;
                verify::verify_journal_commit(&repo.top, &p, j)?;
                return Ok(Report::ok(data(&p, hash, "done", Some(&folder), Some(j))));
            }
            let (_, source) = source_for(call, history)?;
            let graph_folders = graph_folders(&repo, root)?;
            // Every graph root must be ours to move before anything is made.
            apply::roots_writable(graph_folders.iter().map(|(_, dir)| dir.as_path()))?;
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
            let folder = verify::verify_migration_dir(&repo.top, &root_dir, &now)?;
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
            // Verify every derived staging and backup path before clearing
            // stale folders from an earlier rolled-back attempt.
            // Each is removed through no link below its trusted folder: git's
            // common folder for the backups, the worktree for the stages.
            let common = apply::common_dir(&repo.top)?;
            let mut stale = Vec::new();
            for (i, f) in j.folders().iter().enumerate() {
                let (_, staging_root) = verify::verify_staging_path(&repo.top, &now, f)?;
                stale.push((common.as_path(), j.copy_of(i)));
                stale.push((common.as_path(), partial_of(&j.copy_of(i))));
                stale.push((repo.top.as_path(), staging_root));
            }
            for (trusted, stale) in stale {
                if let Ok(meta) = fs::symlink_metadata(&stale) {
                    if meta.file_type().is_symlink() {
                        return Err(GraphError::failure(
                            Code::MigrateStepFailed,
                            format!("refusing to remove symbolic link {}", stale.display()),
                        ));
                    }
                    remove_owned_tree(trusted, &stale).map_err(|e| {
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
            (p, j, folder)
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
    verify::verify_migration_root(&repo.top, &root_dir)?;
    rollback_roots_preflight(&repo, &root_dir)?;
    // No migration folder: nothing to roll back, and no lock (or folder)
    // made to say so.
    if fs::symlink_metadata(&root_dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Err(nothing_to_roll_back());
    }
    let _lock = apply::lock(&root_dir)?;
    let Some(mut journal) = Journal::load(&root_dir)? else {
        return Err(nothing_to_roll_back());
    };
    let folder = verify::verify_journal_folder(&repo.top, &root_dir, &journal)?;
    let (p, _) = load_plan_summary(&folder.join("plan.json"), &journal.plan)?;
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
        Some(&folder),
        Some(&journal),
    )))
}

fn status(call: &Call) -> Result<Report<MigrateData>, GraphError> {
    let repo = open_repo(call, call.folder())?;
    let root_dir = apply::folder_root(&repo)?;
    verify::verify_migration_root(&repo.top, &root_dir)?;
    let Some(journal) = Journal::load(&root_dir)? else {
        return Err(GraphError::not_found(
            Code::MigrateNotMigrated,
            "this worktree has no migration",
        )
        .with_hint("start with `migrate --dry-run`"));
    };
    let folder = verify::verify_journal_folder(&repo.top, &root_dir, &journal)?;
    let (p, body_issues) = load_plan_summary(&folder.join("plan.json"), &journal.plan)?;
    let mut report = Report::ok(data(
        &p,
        &journal.plan,
        journal.stage.as_str(),
        Some(&folder),
        Some(&journal),
    ));
    for issue in body_issues {
        report.diagnostics.push(
            Diagnostic::warning(
                Code::MigrateStepFailed,
                format!("stored plan body damage: {issue}"),
            )
            .with_hint(
                "resume with `migrate --apply` will refuse damaged bodies; undo with \
                 `migrate --rollback` if needed",
            ),
        );
    }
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

    #[test]
    fn load_plan_verifies_restored_payload_digests_and_rejects_tamper_missing_or_extra() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-migrate-load-plan-{}",
            mdkg_format::Uuid7::now()
        ));
        fs::create_dir_all(&dir).unwrap();
        let plan_path = dir.join("plan.json");

        let mut src = plan::tests::source(vec![
            plan::tests::task(1, "", ""),
            plan::NodeFile {
                path: ".mdkg/work/chk-1-c.md".into(),
                content: "---\nid: chk-1\ntype: checkpoint\ntitle: Checkpoint 1\nstatus: done\nscope: [task-1]\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\nDone.\n".into(),
                ws: "root".into(),
            },
        ]);
        src.history = plan::History::Store;
        let p = plan::plan(&src).expect("plan");
        let hash = p.hash();
        store_plan(&plan_path, &p, &hash).expect("store");

        // Valid round-trip loads and restores every write's payload.
        let loaded = load_plan_for_apply(&plan_path, &hash).expect("valid plan loads");
        assert_eq!(loaded.hash(), hash);
        assert!(loaded.verify_contents().is_ok());

        let write_path = p
            .files
            .iter()
            .find(|f| f.action == Action::Write)
            .expect("a write")
            .path
            .clone();
        let delete_path = p
            .files
            .iter()
            .find(|f| f.action == Action::Delete)
            .expect("a delete")
            .path
            .clone();
        let raw_valid = fs::read(&plan_path).unwrap();

        // 1. Tampered payload bytes with untouched recorded `after` digest -> fails closed.
        let mut tampered: StoredPlan = serde_json::from_slice(&raw_valid).unwrap();
        tampered
            .contents
            .insert(write_path.clone(), "TAMPERED PAYLOAD\n".into());
        fs::write(&plan_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let err = load_plan_for_apply(&plan_path, &hash).expect_err("tampered payload must fail");
        assert_eq!(err.diagnostic.code, Code::MigrateStepFailed);

        // 2. Missing payload for a write -> fails closed (never falls back to empty bytes).
        let mut missing: StoredPlan = serde_json::from_slice(&raw_valid).unwrap();
        missing.contents.remove(&write_path);
        fs::write(&plan_path, serde_json::to_vec(&missing).unwrap()).unwrap();
        let err = load_plan_for_apply(&plan_path, &hash).expect_err("missing payload must fail");
        assert_eq!(err.diagnostic.code, Code::MigrateStepFailed);

        // 3. Extra unreferenced payload key -> fails closed.
        let mut extra: StoredPlan = serde_json::from_slice(&raw_valid).unwrap();
        extra
            .contents
            .insert(".mdkg/work/extra-injected.md".into(), "extra\n".into());
        fs::write(&plan_path, serde_json::to_vec(&extra).unwrap()).unwrap();
        let err = load_plan_for_apply(&plan_path, &hash).expect_err("extra payload must fail");
        assert_eq!(err.diagnostic.code, Code::MigrateStepFailed);

        // 4. Unexpected payload for a deleted file -> fails closed.
        let mut deleted_payload: StoredPlan = serde_json::from_slice(&raw_valid).unwrap();
        deleted_payload
            .contents
            .insert(delete_path, "should not exist\n".into());
        fs::write(&plan_path, serde_json::to_vec(&deleted_payload).unwrap()).unwrap();
        let err = load_plan_for_apply(&plan_path, &hash).expect_err("payload for delete must fail");
        assert_eq!(err.diagnostic.code, Code::MigrateStepFailed);

        // 5. Mutating in-memory payload bytes changes Plan::hash() and fails verify_contents().
        let mut mutated = loaded;
        let target = mutated
            .files
            .iter_mut()
            .find(|f| f.path == write_path)
            .unwrap();
        target.content = Some("MUTATED IN MEMORY\n".into());
        assert_ne!(mutated.hash(), hash);
        assert!(mutated.verify_contents().is_err());

        fs::remove_dir_all(&dir).ok();
    }
}
