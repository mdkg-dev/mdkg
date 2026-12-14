//! `graph.validate`: the graph's node files checked against its config and
//! templates, with the committed mail settings, on the call's graph files.
//! With `changed_only`, warnings only on the graph files changed since the
//! code base (every error still counts, as in 0.6.0). With `ready`, a
//! goal's scope tasks checked for pull-readiness instead ([`ready`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::git as raw;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError, config, validate as v};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Call;
use crate::kernel::Mode;
use crate::leases::graph::{git, graph_warning};
use crate::store::git_error;

mod ready;
pub use ready::{NotReady, ReadyData};

/// What `validate` reports.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ValidateData {
    /// Node files checked.
    pub checked: usize,
    pub errors: usize,
    pub warnings: usize,
    /// With `--changed-only`: files changed since the branch left main.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<usize>,
    /// Distinct task files reported as legacy warnings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_tasks: Option<usize>,
    /// A deterministic candidate for a graph's initial EARS baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<LegacyBaseline>,
    /// With `--ready <goal>`: the goal's scope tasks and which aren't
    /// ready to pull.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadyData>,
}

/// `validate`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValidateRequest {
    /// Warnings only on the graph files changed since the code base
    /// (`mdkg.mainRef`); every error still counts.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub changed_only: bool,
    /// Report unchanged task files in the repository's approved EARS baseline as warnings.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub legacy: bool,
    /// Preview a shrink-only EARS manifest for this starting commit.
    pub emit_baseline: Option<String>,
    /// Check only this goal's scope tasks: each open one missing EARS
    /// requirements, Out of scope, Limits or Done when, holding template
    /// text, or landed but not closed. Fails when any isn't ready, or the
    /// scope holds no task.
    pub ready: Option<String>,
    /// How text output shows warnings (none); the report always carries
    /// every one.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub quiet: bool,
    /// How text output shows warnings (each in full); the report always
    /// carries every one.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub warnings: bool,
}

/// The graph-owned file carrying the initial approval and any reductions.
const BASELINE_PATH: &str = ".mdkg/ears-baseline.json";

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LegacyBaseline {
    graph_id: String,
    commit: String,
    files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    local_files: BTreeMap<String, String>,
}

fn baseline_error(message: impl Into<String>) -> GraphError {
    GraphError::usage(Code::UsageInvalidArguments, message).at(BASELINE_PATH, None)
}

fn parse_baseline(bytes: &[u8], graph_id: &str) -> Result<LegacyBaseline, GraphError> {
    let invalid = || baseline_error("invalid EARS baseline graph, path or digest");
    let baseline: LegacyBaseline = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if baseline.graph_id != graph_id
        || baseline
            .files
            .iter()
            .chain(&baseline.local_files)
            .any(|(path, digest)| {
                mdkg_graph::store_work::is_store_path(path)
                    || path.split('/').any(|part| matches!(part, "" | "." | ".."))
                    || mdkg_format::Digest::parse(digest).is_none()
            })
    {
        return Err(invalid());
    }
    Ok(baseline)
}

struct BaselineGit {
    common: PathBuf,
    prefix: PathBuf,
    head: String,
    graph_id: String,
    cap: usize,
}

fn retirement_marker(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default();
    let digest = mdkg_format::Digest::of_bytes(name.as_encoded_bytes()).to_string();
    path.with_file_name(format!(
        ".mdkg-ears-retired-{}",
        digest.trim_start_matches("sha256:")
    ))
}

fn local_task_retired(path: &Path) -> Result<bool, GraphError> {
    match fs::symlink_metadata(retirement_marker(path)) {
        Ok(meta) if meta.is_file() => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => Err(GraphError::failure(
            Code::IoReadFailed,
            "can't verify a local EARS retirement record",
        )),
    }
}

/// Remember a successful local repair across restores. The record is
/// made durable before replacing the old bytes, so an interrupted write
/// can retire the exemption but can never bring it back.
pub(crate) fn retire_local_task(
    repo: &crate::leases::repo::Repo,
    path: &Path,
    previous: &[u8],
    next: &[u8],
) -> Result<(), GraphError> {
    if previous == next
        || !v::check_task_write(&String::from_utf8_lossy(previous), "")
            .is_err_and(|e| e.kind == ErrorKind::Validation)
    {
        return Ok(());
    }
    let config = config::load(&repo.root)?;
    let Some(local) = config
        .store_work_dir
        .as_ref()
        .and_then(|work| path.strip_prefix(work).ok())
        .and_then(Path::to_str)
    else {
        return Ok(());
    };
    let head = if let Some(mode) = &repo.mode {
        Some(mode.commit())
    } else {
        mdkg_git::rev_verify(&repo.top, "HEAD^{commit}").map_err(git_error)?
    };
    let Some(head) = head else {
        return Ok(());
    };
    let git = BaselineGit::at(&repo.top, Path::new(&repo.prefix), head, &config)?;
    let Some(oid) = git.blob_at(&git.head, BASELINE_PATH)? else {
        return Ok(());
    };
    if !parse_baseline(&git.blob(&oid)?, &git.graph_id)?
        .local_files
        .contains_key(local)
    {
        return Ok(());
    }
    let marker = retirement_marker(path);
    let parent = marker.parent().expect("local work has a parent");
    let failed = |e: std::io::Error| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("can't record the local task's EARS retirement: {e}"),
        )
    };
    if parent.canonicalize().map_err(failed)? != parent {
        return Err(GraphError::failure(
            Code::IoWriteFailed,
            "a local EARS retirement cannot be recorded through a linked directory",
        ));
    }
    match fs::File::create_new(&marker) {
        Ok(file) => file.sync_all().map_err(failed)?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && local_task_retired(path)? => {}
        Err(e) => return Err(failed(e)),
    }
    mdkg_format::fs::sync_dir(parent).map_err(failed)
}

impl BaselineGit {
    fn new(call: &Call, config: &config::Config) -> Result<Self, GraphError> {
        let graph = call.graph()?;
        let head = if graph.mode == Mode::Ref {
            graph
                .ref_context
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map(|mode| mode.commit())
                .ok_or_else(|| {
                    baseline_error("the graph ref's commit is not bound for EARS validation")
                })?
        } else {
            mdkg_git::commit_of(call.top(), "HEAD").map_err(git_error)?
        };
        let prefix = graph
            .root
            .strip_prefix(call.top())
            .map_err(|_| baseline_error("the graph root is outside its Git checkout"))?;
        Self::at(call.top(), prefix, head, config)
    }

    fn at(
        top: &Path,
        prefix: &Path,
        head: String,
        config: &config::Config,
    ) -> Result<Self, GraphError> {
        Ok(Self {
            common: mdkg_git::common_dir(top).map_err(git_error)?,
            prefix: prefix.to_path_buf(),
            head,
            graph_id: config
                .graph_id
                .ok_or_else(|| baseline_error("EARS baselines require a format 0.7 graph"))?
                .to_string(),
            cap: usize::try_from(config.limits.max_file_bytes).unwrap_or(usize::MAX),
        })
    }

    fn blob_at(&self, commit: &str, path: &str) -> Result<Option<String>, GraphError> {
        let path = self.prefix.join(path);
        let path = path
            .to_str()
            .ok_or_else(|| baseline_error("EARS paths must be UTF-8"))?;
        let out = self.read(&[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            commit,
            "--",
            path,
        ])?;
        if out.is_empty() {
            return Ok(None);
        }
        let row =
            std::str::from_utf8(&out).map_err(|_| baseline_error("invalid Git tree entry"))?;
        let fields = row.strip_suffix('\0').and_then(|row| row.split_once('\t'));
        let Some((metadata, name)) = fields else {
            return Err(baseline_error("invalid Git tree entry"));
        };
        let mut info = metadata.split(' ');
        match (info.next(), info.next(), info.next(), info.next()) {
            (Some("100644" | "100755"), Some("blob"), Some(oid), None) if name == path => {
                Ok(Some(oid.to_string()))
            }
            _ => Err(baseline_error(
                "EARS baseline paths must name regular Git files",
            )),
        }
    }

    fn read(&self, args: &[&str]) -> Result<Vec<u8>, GraphError> {
        mdkg_git::history::read(&self.common, args)
            .map_err(git_error)?
            .filter(|out| out.success())
            .map(|out| out.stdout)
            .ok_or_else(|| {
                GraphError::failure(
                    Code::IoGitFailed,
                    "can't read the EARS baseline's Git history",
                )
            })
    }

    fn blob(&self, oid: &str) -> Result<Vec<u8>, GraphError> {
        mdkg_git::history::bounded_blob(&self.common, oid, self.cap).map_err(git_error)
    }

    fn lineage(&self, commit: &str) -> Result<Vec<(String, String)>, GraphError> {
        mdkg_git::history::first_parent_ranges(&self.common, commit, &self.head).map_err(git_error)
    }

    /// The first version commits the approval. Every later committed
    /// version can remove entries but cannot add or replace them. Once
    /// removed, the whole manifest, like an entry, cannot be restored.
    fn check_history(&self, baseline: &LegacyBaseline) -> Result<(), GraphError> {
        let history = self.lineage(&baseline.commit)?;
        // A changed anchor cannot conceal an earlier reduction or removal.
        let older = self.read(&[
            "rev-list",
            "--first-parent",
            "--end-of-options",
            &baseline.commit,
        ])?;
        let oldest = std::str::from_utf8(&older)
            .ok()
            .and_then(|text| text.lines().last())
            .ok_or_else(|| baseline_error("could not read the EARS baseline's starting history"))?;
        let manifest_path = self.prefix.join(BASELINE_PATH);
        let manifest_path = manifest_path
            .to_str()
            .ok_or_else(|| baseline_error("EARS paths must be UTF-8"))?;
        if self.blob_at(oldest, BASELINE_PATH)?.is_some()
            || !mdkg_git::hand_edits::path_history(
                &self.common,
                oldest,
                &baseline.commit,
                &[manifest_path.to_owned()],
                1,
            )
            .map_err(git_error)?
            .ok_or_else(|| baseline_error("could not verify the EARS baseline's starting history"))?
            .is_empty()
        {
            return Err(baseline_error(
                "the EARS starting commit must predate the first committed baseline",
            ));
        }
        let mut previous: Option<LegacyBaseline> = None;
        let mut last_blob = None;
        for commit in
            std::iter::once(&baseline.commit).chain(history.iter().map(|(_, child)| child))
        {
            let oid = self.blob_at(commit, BASELINE_PATH)?;
            if oid == last_blob {
                continue;
            }
            let next = if let Some(oid) = &oid {
                parse_baseline(&self.blob(oid)?, &self.graph_id)?
            } else {
                LegacyBaseline {
                    graph_id: self.graph_id.clone(),
                    commit: baseline.commit.clone(),
                    files: BTreeMap::new(),
                    local_files: BTreeMap::new(),
                }
            };
            let subset = |before: &BTreeMap<String, String>, after: &BTreeMap<String, String>| {
                after
                    .iter()
                    .all(|(path, digest)| before.get(path) == Some(digest))
            };
            if next.commit != baseline.commit
                || previous.as_ref().is_some_and(|before| {
                    !subset(&before.files, &next.files)
                        || !subset(&before.local_files, &next.local_files)
                })
            {
                return Err(baseline_error(
                    "the committed EARS baseline may only shrink",
                ));
            }
            previous = Some(next);
            last_blob = oid;
        }
        Ok(())
    }

    fn touched(&self, commit: &str) -> Result<BTreeSet<String>, GraphError> {
        let range = format!("{commit}..{}", self.head);
        let bytes = self.read(&[
            "log",
            "--no-show-signature",
            "--diff-merges=first-parent",
            "--ignore-submodules=none",
            "--no-renames",
            "--name-only",
            "-z",
            "--format=",
            &range,
        ])?;
        Ok(bytes
            .split(|byte| *byte == 0)
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter_map(|path| Path::new(path).strip_prefix(&self.prefix).ok()?.to_str())
            .map(str::to_owned)
            .collect())
    }
}

/// Only the committed file confers exemptions. Tracked tasks also lose
/// their exemption after any committed edit, including on a merged branch.
fn legacy_baseline(
    git: &BaselineGit,
    root: &Path,
    config: &config::Config,
) -> Result<HashMap<String, String>, GraphError> {
    let oid = git
        .blob_at(&git.head, BASELINE_PATH)?
        .ok_or_else(|| baseline_error("no committed EARS baseline for this graph"))?;
    let bytes = git.blob(&oid)?;
    let baseline = parse_baseline(&bytes, &git.graph_id)?;
    git.check_history(&baseline)?;
    let mut files: HashMap<_, _> = baseline.files.into_iter().collect();
    if !files.is_empty() {
        for changed in git.touched(&baseline.commit)? {
            files.remove(&changed);
        }
    }
    if let Some(work) = &config.store_work_dir {
        for (path, digest) in baseline.local_files {
            let file = work.join(path);
            if !local_task_retired(&file)? {
                files.insert(mdkg_graph::index::relative_path(root, &file), digest);
            }
        }
    }
    Ok(files)
}

fn emit_baseline(
    git: &BaselineGit,
    commit: &str,
    root: &Path,
    config: &config::Config,
    findings: &BTreeMap<String, String>,
) -> Result<LegacyBaseline, GraphError> {
    let eligible = if let Some(oid) = git.blob_at(&git.head, BASELINE_PATH)? {
        let approved = parse_baseline(&git.blob(&oid)?, &git.graph_id)?;
        if commit != approved.commit {
            return Err(baseline_error("the EARS starting commit cannot change"));
        }
        Some(legacy_baseline(git, root, config)?)
    } else {
        git.lineage(commit)?;
        None
    };
    let touched = if eligible.is_none() {
        git.touched(commit)?
    } else {
        BTreeSet::new()
    };
    let mut files = BTreeMap::new();
    let mut local_files = BTreeMap::new();
    for (path, digest) in findings {
        if eligible
            .as_ref()
            .is_some_and(|files| files.get(path) != Some(digest))
        {
            continue;
        }
        let file = root.join(path);
        if let Some(local) = config
            .store_work_dir
            .as_ref()
            .and_then(|work| file.strip_prefix(work).ok())
        {
            if !local_task_retired(&file)? {
                local_files.insert(local.to_string_lossy().into_owned(), digest.clone());
            }
        } else {
            let changed =
                || baseline_error(format!("task {path} differs from the starting commit"));
            let oid = git.blob_at(commit, path)?.ok_or_else(changed)?;
            if touched.contains(path)
                || mdkg_format::Digest::of_bytes(&git.blob(&oid)?).to_string() != *digest
            {
                return Err(changed());
            }
            files.insert(path.clone(), digest.clone());
        }
    }
    Ok(LegacyBaseline {
        graph_id: git.graph_id.clone(),
        commit: commit.to_owned(),
        files,
        local_files,
    })
}

/// `graph.validate`.
pub(crate) fn validate(call: &Call, req: &ValidateRequest) -> Report<ValidateData> {
    run(call, req).unwrap_or_else(crate::op::failed)
}

fn run(call: &Call, req: &ValidateRequest) -> Result<Report<ValidateData>, GraphError> {
    if let Some(goal) = &req.ready {
        if req.emit_baseline.is_some() || req.legacy || req.changed_only {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "--ready cannot be combined with --emit-baseline, --legacy or --changed-only",
            ));
        }
        return ready::run(call, goal);
    }
    let root = call.files()?;
    let config = config::load(root)?;
    if req.emit_baseline.is_some() && (req.legacy || req.changed_only) {
        return Err(baseline_error(
            "--emit-baseline cannot be combined with --legacy or --changed-only",
        ));
    }
    let baseline_git = (req.legacy || req.emit_baseline.is_some())
        .then(|| BaselineGit::new(call, &config))
        .transpose()?;
    let legacy = if let Some(git) = baseline_git.as_ref().filter(|_| req.legacy) {
        legacy_baseline(git, root, &config)?
    } else {
        HashMap::new()
    };
    let mut receipt = v::validate_tasks_at(root, call.top(), &config, &legacy)?;
    if let Some((commit, git)) = req.emit_baseline.as_deref().zip(baseline_git.as_ref()) {
        let baseline = emit_baseline(git, commit, root, &config, &receipt.task_digests)?;
        return Ok(Report::ok(ValidateData {
            checked: receipt.checked,
            errors: 0,
            warnings: 0,
            changed: None,
            legacy_tasks: None,
            baseline: Some(baseline),
            ready: None,
        }));
    }
    let legacy_tasks = req.legacy.then(|| {
        receipt
            .task_digests
            .iter()
            .filter(|(path, digest)| legacy.get(*path) == Some(*digest))
            .count()
    });
    let ref_mode = call.graph()?.mode == Mode::Ref;
    if ref_mode {
        drop_cache_mirror_warnings(&mut receipt.warnings);
    }
    // The committed mail settings, which refuse every send and ack when
    // invalid (e2e 0.7.1 B13).
    if let Some(committed) = committed_config(call, root, ref_mode) {
        match committed {
            Ok(committed) => receipt.errors.extend(
                crate::mail::mail_settings_errors(&committed)
                    .into_iter()
                    .chain(crate::entries::gate::blocking_severity(&committed).err())
                    .map(|e| *e.diagnostic),
            ),
            Err(e) => receipt.errors.push(*e.diagnostic),
        }
    }
    let mut notices = Vec::new();
    let (errors, warnings, changed) = if req.changed_only {
        let changed = changed_graph_paths(call, root, ref_mode, &mut notices)?;
        (
            // As in 0.6.0: every error, and only warnings on changed files.
            receipt.errors,
            keep_changed(receipt.warnings, &changed),
            Some(changed.len()),
        )
    } else {
        (receipt.errors, receipt.warnings, None)
    };
    let data = ValidateData {
        checked: receipt.checked,
        errors: errors.len(),
        warnings: warnings.len(),
        changed,
        legacy_tasks,
        baseline: None,
        ready: None,
    };
    let failed = !errors.is_empty();
    let mut report = Report::ok(data);
    report.diagnostics = errors.into_iter().chain(warnings).chain(notices).collect();
    if failed {
        report.failure = Some(ErrorKind::Validation);
    }
    Ok(report)
}

/// The committed config the mail settings are read from: the checkout's
/// (in graph-ref mode, the invoking checkout's). `None` when the checkout
/// can't be opened as a repository, where there's nothing committed.
fn committed_config(
    call: &Call,
    root: &Path,
    ref_mode: bool,
) -> Option<Result<serde_json::Value, GraphError>> {
    if ref_mode {
        return Some(
            mdkg_session::orchestration::config_authority_or_absent_checked(call.top())
                .map_err(mdkg_session::error::RunError::into_graph_error)
                .map(|a| a.map_or(serde_json::Value::Null, |authority| authority.config)),
        );
    }
    let repo = crate::leases::repo::Repo::open(root, None, None).ok()?;
    Some(repo.committed_config())
}

/// In graph-ref mode validate reads the graph's files, which hold no skill
/// mirrors; `skills validate` checks the checkout's, so the files' mirror
/// warnings go.
pub fn drop_cache_mirror_warnings(warnings: &mut Vec<Diagnostic>) {
    warnings.retain(|d| {
        !matches!(
            d.code,
            Code::SkillMirrorMissing | Code::SkillMirrorManifestMissing
        )
    });
}

/// Keeps diagnostics about changed files; drops ones with no file, as
/// 0.6.0 does for warnings.
fn keep_changed(diagnostics: Vec<Diagnostic>, changed: &BTreeSet<String>) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .filter(|d| d.path.as_ref().is_some_and(|p| changed.contains(p)))
        .collect()
}

/// Graph paths changed on this branch since main, relative to the graph
/// root. In graph-ref mode, the graph paths the graph files' commit
/// changed since the code base (`mainRef`); none, with a
/// `graph.no_code_base` notice, when no code base resolves.
fn changed_graph_paths(
    call: &Call,
    root: &Path,
    ref_mode: bool,
    notices: &mut Vec<Diagnostic>,
) -> Result<BTreeSet<String>, GraphError> {
    if ref_mode {
        return Ok(match ref_changed_paths(call, call.top())? {
            Some(changed) => changed,
            None => {
                notices.push(graph_warning(
                    "graph.no_code_base",
                    "no code base (mdkg.mainRef) resolves, so no graph path counts as changed",
                ));
                BTreeSet::new()
            }
        });
    }
    // Read-only: a `.git` git skipped is a git problem here, not a store.
    let repo = crate::leases::repo::Repo::open(root, None, None).map_err(|e| {
        if e.diagnostic.code == Code::CoordStoreFailed {
            GraphError::failure(
                Code::IoGitFailed,
                format!("can't tell which files changed: {}", e.diagnostic.message),
            )
            .with_hint(e.diagnostic.hint.clone().unwrap_or_default())
        } else {
            e
        }
    })?;
    let changed =
        git::changed_since(&repo.top, &mdkg_git::main_ref(&repo.top)).map_err(git_error)?;
    Ok(changed
        .into_iter()
        .filter_map(|p| p.strip_prefix(&repo.prefix).map(String::from))
        .collect())
}

/// Graph paths changed since the code base (`mainRef`'s tree against the
/// commit the graph files hold), repository-relative; `None` when no code
/// base resolves. Read from the graph ref's settings and the graph files'
/// manifest, so it needs no command's binding (serve and MCP hold none).
fn ref_changed_paths(call: &Call, checkout: &Path) -> Result<Option<BTreeSet<String>>, GraphError> {
    let graph = mdkg_graph::graphref::resolve(checkout).map_err(crate::leases::graph::from_ref)?;
    let Some(base) = graph.and_then(|g| g.main_ref_base) else {
        return Ok(None);
    };
    if mdkg_git::commit_of(checkout, &base).is_err() {
        return Ok(None);
    }
    if let Ok(g) = call.graph()
        && let Some(mode) = g
            .ref_context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    {
        return changed_paths(checkout, &base, &mode.commit(), &mode.paths)
            .map(Some)
            .map_err(git_error);
    }
    let manifest = mdkg_graph::cache::Cache::open_read_only(checkout)
        .and_then(|cache| cache.manifest())
        .map_err(crate::leases::graph::from_write)?
        .ok_or_else(|| {
            GraphError::failure(
                Code::IoGitFailed,
                "the graph files have no manifest, so no change can be read",
            )
        })?;
    changed_paths(checkout, &base, &manifest.commit, &manifest.paths)
        .map(Some)
        .map_err(git_error)
}

/// `git diff --name-only` of `paths` between `base` and `commit`.
fn changed_paths(
    checkout: &Path,
    base: &str,
    commit: &str,
    paths: &[String],
) -> std::io::Result<BTreeSet<String>> {
    let mut diff = raw::command(checkout)
        .args(["diff", "--name-only", "-z", "--no-renames"])
        .arg(base)
        .arg(commit)
        .arg("--");
    for p in paths {
        diff = diff.arg(format!(":(literal){p}"));
    }
    let out = diff.run(None)?;
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "git diff: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|r| !r.is_empty())
        .map(|r| String::from_utf8_lossy(r).into_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A query gives its flags as text and a JSON body as booleans: both
    /// decode, and anything else is refused.
    #[test]
    fn flags_come_as_booleans_or_their_text() {
        let req = |v: serde_json::Value| serde_json::from_value::<ValidateRequest>(v);
        let given = req(serde_json::json!({"changed_only": "true", "quiet": false}))
            .expect("text and boolean");
        assert!(given.changed_only && !given.quiet && !given.warnings);
        assert!(
            req(serde_json::json!({"warnings": true}))
                .expect("bool")
                .warnings
        );
        assert!(!req(serde_json::json!({})).expect("absent").changed_only);
        assert!(req(serde_json::json!({"quiet": "maybe"})).is_err());
        assert!(req(serde_json::json!({"quiet": 1})).is_err());
    }

    #[test]
    fn ref_mode_drops_only_the_cache_mirror_warnings() {
        let mut warnings = vec![
            Diagnostic::warning(Code::SkillMirrorMissing, "missing"),
            Diagnostic::warning(Code::SkillMirrorManifestMissing, "no manifest"),
            Diagnostic::warning(Code::SkillLegacyFile, "legacy"),
        ];
        drop_cache_mirror_warnings(&mut warnings);
        let codes: Vec<Code> = warnings.iter().map(|d| d.code).collect();
        assert_eq!(codes, [Code::SkillLegacyFile]);
    }

    #[test]
    fn only_warnings_on_changed_files_are_kept() {
        let at = |path: Option<&str>| {
            let mut d = Diagnostic::warning(Code::SkillLegacyFile, "w");
            d.path = path.map(String::from);
            d
        };
        let changed: BTreeSet<String> = [".mdkg/work/a.md".to_string()].into();
        let kept = keep_changed(
            vec![
                at(Some(".mdkg/work/a.md")),
                at(Some(".mdkg/work/b.md")),
                at(None),
            ],
            &changed,
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path.as_deref(), Some(".mdkg/work/a.md"));
    }
}
