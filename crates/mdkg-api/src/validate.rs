//! `graph.validate`: the graph's node files checked against its config and
//! templates, with the committed mail settings, on the call's graph files.
//! With `changed_only`, warnings only on the graph files changed since the
//! code base (every error still counts, as in 0.6.0).

use std::collections::BTreeSet;
use std::path::Path;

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
}

/// `validate`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValidateRequest {
    /// Warnings only on the graph files changed since the code base
    /// (`mdkg.mainRef`); every error still counts.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub changed_only: bool,
    /// How text output shows warnings (none); the report always carries
    /// every one.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub quiet: bool,
    /// How text output shows warnings (each in full); the report always
    /// carries every one.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub warnings: bool,
}

/// `graph.validate`.
pub(crate) fn validate(call: &Call, req: &ValidateRequest) -> Report<ValidateData> {
    run(call, req).unwrap_or_else(crate::op::failed)
}

fn run(call: &Call, req: &ValidateRequest) -> Result<Report<ValidateData>, GraphError> {
    let root = call.files()?;
    let config = config::load(root)?;
    let mut receipt = v::validate_at(root, call.top(), &config)?;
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
        return Ok(match ref_changed_paths(call.top())? {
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
fn ref_changed_paths(checkout: &Path) -> Result<Option<BTreeSet<String>>, GraphError> {
    let graph = mdkg_graph::graphref::resolve(checkout).map_err(crate::leases::graph::from_ref)?;
    let Some(base) = graph.and_then(|g| g.main_ref_base) else {
        return Ok(None);
    };
    if mdkg_git::commit_of(checkout, &base).is_err() {
        return Ok(None);
    }
    let manifest = mdkg_graph::cache::Cache::open(checkout)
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
