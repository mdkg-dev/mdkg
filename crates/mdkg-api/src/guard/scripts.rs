//! The tracked script path set and its dated or permanent allowances.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;

use mdkg_format::{Code, Diagnostic};
use mdkg_git::source::{IndexedFile, SourceRepo};
use mdkg_graph::{ErrorKind, GraphError};
use toml_edit::DocumentMut;

use super::baseline::{Base, Entry, Ownership};
use super::{CONFIG, Check, Config, Violation, repository_path};

pub(super) fn parse(
    doc: &DocumentMut,
    ownership: &mut Ownership<'_>,
) -> Result<BTreeSet<String>, String> {
    let mut paths = BTreeSet::<String>::new();
    let Some((key, rows)) = doc.iter().next() else {
        return Ok(paths);
    };
    if key != "script" || doc.len() != 1 {
        return Err("expected only [[script]] rows".into());
    }
    let rows = rows
        .as_array_of_tables()
        .ok_or("expected [[script]] rows")?;
    for row in rows {
        let path = row
            .get("path")
            .and_then(|p| p.as_str())
            .filter(|p| {
                !p.contains('\0') && p.split('/').all(|part| !matches!(part, "" | "." | ".."))
            })
            .ok_or("script path must be a relative Git path")?;
        if row
            .iter()
            .any(|(key, _)| !matches!(key, "path" | "owner" | "expires" | "reason"))
        {
            return Err(format!(
                "{path}: expected only path, owner, expires and reason"
            ));
        }
        if paths.last().is_some_and(|last| path <= last.as_str()) {
            return Err(format!("{path}: script paths must be unique and sorted"));
        }
        let mut lifetime = row.clone().into_inline_table();
        if let Some(reason) = lifetime.remove("reason") {
            lifetime.insert("permanent", reason);
        } else if !lifetime.contains_key("expires") {
            return Err(format!(
                "{path}: needs an owner and expires, or a permanent reason"
            ));
        }
        ownership.check(Entry::Row(path.to_owned()), &lifetime)?;
        paths.insert(path.to_owned());
    }
    Ok(paths)
}

/// A repository with no script policy need not opt in. A retained policy
/// still requires the check if the configured baseline folder changes.
pub(super) fn require_enabled(
    top: &Path,
    config: &Config,
    confined: bool,
) -> Result<(), GraphError> {
    let check = Check::ScriptFiles;
    if config.checks.contains(&check) {
        return Ok(());
    }
    for folder in [config.baselines.as_str(), "guard"] {
        let baseline = Path::new(folder).join(check.baseline());
        let present = repository_path(top, Path::new(folder))
            .and_then(|folder| fs::symlink_metadata(folder.join(check.baseline())));
        match present {
            Ok(_) => return Err(unselected(&baseline)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(unreadable(&display(&baseline), error.kind())),
        }
    }
    let marker = top.join(".git");
    let metadata = |path: &Path| match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unreadable(".git", error.kind())),
    };
    let Some(entry) = metadata(&marker)? else {
        return Ok(());
    };
    if entry.is_dir() {
        // An empty marker can locate guard.toml without holding a Git
        // repository. Any checkout metadata still requires an index read.
        let mut has_git_metadata = false;
        for name in [
            "HEAD",
            "index",
            "config",
            "objects",
            "refs",
            "commondir",
            "gitdir",
        ] {
            if metadata(&marker.join(name))?.is_some() {
                has_git_metadata = true;
                break;
            }
        }
        if !has_git_metadata {
            return Ok(());
        }
    }
    let repo = open_source(top, confined)?;
    check_selection(&index(&repo)?, None)
}

/// The guard's script classification for an indexed file or a committed
/// export source. Only extensionless files need the shebang probe.
pub fn is_script(path: &Path, shebang: impl FnOnce() -> io::Result<bool>) -> io::Result<bool> {
    Ok(match path.extension() {
        Some(ext) => matches!(
            ext.to_str(),
            Some(
                "sh" | "bash"
                    | "zsh"
                    | "fish"
                    | "py"
                    | "js"
                    | "mjs"
                    | "cjs"
                    | "ts"
                    | "rb"
                    | "pl"
                    | "lua"
                    | "ps1"
                    | "command"
            )
        ),
        None => shebang()?,
    })
}

pub(super) fn check(
    top: &Path,
    baseline_path: &str,
    baseline: &BTreeSet<String>,
    base: Option<&Base>,
    confined: bool,
    counts: &mut BTreeMap<String, usize>,
) -> Result<Vec<Violation>, GraphError> {
    let repo;
    let source = if let Some(base) = base {
        base.source()
    } else {
        repo = open_source(top, confined)?;
        &repo
    };
    let files = index(source)?;
    check_selection(&files, Some(Path::new(baseline_path)))?;
    let rule = Check::ScriptFiles.baseline();
    let listed: BTreeSet<_> = baseline.iter().map(Path::new).collect();
    let mut tracked = BTreeSet::new();
    for file in &files {
        let path = &file.path;
        let script = is_script(path, || file.starts_with(b"#!"))
            .map_err(|error| unreadable(&display(path), error.kind()))?;
        if script && tracked.insert(path.as_path()) {
            let folder = path
                .parent()
                .and_then(|parent| parent.iter().next())
                .map_or_else(
                    || ".".to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
            *counts.entry(folder).or_default() += 1;
        }
    }
    let mut violations = Vec::new();
    for path in tracked.difference(&listed) {
        let path = display(path);
        violations.push(Violation {
            rule: rule.to_owned(),
            message: format!("tracked script {path} has no baseline row"),
            path: Some(path),
            line: None,
            entry: None,
        });
    }
    for path in listed.difference(&tracked) {
        let path = display(path);
        violations.push(Violation {
            rule: rule.to_owned(),
            message: format!("stale baseline row: {path} is no longer a tracked script"),
            path: None,
            line: None,
            entry: Some(path),
        });
    }
    Ok(violations)
}

fn open_source(top: &Path, confined: bool) -> Result<SourceRepo, GraphError> {
    if confined {
        SourceRepo::confined(top)
    } else {
        SourceRepo::at_checkout_root(top)
    }
    .map_err(|error| unreadable(".git", error.kind()))
}

fn index(repo: &SourceRepo) -> Result<Vec<IndexedFile<'_>>, GraphError> {
    repo.index_regular_files()
        .map_err(|error| unreadable("the Git index", error.kind()))
}

/// The registered baseline name is reserved in the index, independently
/// of the worktree's guard.toml. An indexed baseline must be selected.
fn check_selection(files: &[IndexedFile<'_>], selected: Option<&Path>) -> Result<(), GraphError> {
    let name = OsStr::new(Check::ScriptFiles.baseline());
    let selected = selected.map(|path| path.strip_prefix(".").unwrap_or(path));
    if let Some(file) = files
        .iter()
        .find(|file| file.path.file_name() == Some(name) && Some(file.path.as_path()) != selected)
    {
        return Err(unselected(&file.path));
    }
    Ok(())
}

fn unselected(baseline: &Path) -> GraphError {
    GraphError::new(
        ErrorKind::Validation,
        Diagnostic::error(
            Code::GuardViolation,
            format!(
                "{CONFIG} must enable script-files with baseline {}",
                display(baseline)
            ),
        )
        .at(CONFIG, None),
    )
}

fn display(path: &Path) -> String {
    path.to_str()
        .map_or_else(|| format!("{path:?}"), str::to_owned)
}

fn unreadable(path: &str, kind: io::ErrorKind) -> GraphError {
    GraphError::failure(
        Code::IoReadFailed,
        format!("script-files can't read {path}: {kind}"),
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::guard::{GuardRequest, check_repository};

    #[test]
    fn script_files_ignores_unreadable_git_entry_in_common_dir() {
        let dir = std::env::temp_dir().join(format!("mdkg-guard-{}", mdkg_format::Uuid7::now()));
        crate::test_git::init(&dir, "fixture");
        fs::create_dir(dir.join("guard")).expect("baseline folder");
        fs::write(dir.join("guard/script-files.toml"), "").expect("empty script baseline");
        fs::write(
            dir.join(CONFIG),
            "baselines = \"guard\"\nchecks = [\"script-files\"]\n",
        )
        .expect("script guard config");
        let placeholder = dir.join(".git/.git");
        fs::create_dir(&placeholder).expect("sandbox placeholder");
        fs::set_permissions(&placeholder, fs::Permissions::from_mode(0o000))
            .expect("make the placeholder unreadable");

        let report = check_repository(&dir, &GuardRequest::default());

        fs::remove_dir(placeholder).expect("remove the empty placeholder");
        fs::remove_dir_all(dir).expect("remove fixture");
        assert!(report.failure.is_none(), "{:?}", report.diagnostics);
        assert_eq!(
            report.data.expect("guard report").checks[0].status,
            "passed"
        );
    }

    #[test]
    fn script_files_allows_inert_worktree_config_after_sparse_checkout_disable() {
        let dir = std::env::temp_dir().join(format!("mdkg-guard-{}", mdkg_format::Uuid7::now()));
        crate::test_git::init(&dir, "main");
        fs::create_dir(dir.join("guard")).expect("baseline folder");
        fs::write(dir.join("guard/script-files.toml"), "").expect("empty script baseline");
        fs::write(
            dir.join(CONFIG),
            "baselines = \"guard\"\nchecks = [\"script-files\"]\n",
        )
        .expect("script guard config");
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);
        run_git(&["sparse-checkout", "init"]);
        run_git(&["sparse-checkout", "disable"]);
        run_git(&[
            "config",
            "--local",
            "--unset-all",
            "extensions.worktreeConfig",
        ]);
        assert!(
            dir.join(".git/config.worktree").is_file(),
            "expected leftover inert config.worktree"
        );

        let report = check_repository(
            &dir,
            &GuardRequest {
                base: Some("HEAD".to_owned()),
                ..GuardRequest::default()
            },
        );
        fs::remove_dir_all(dir).expect("remove fixture");
        assert!(report.failure.is_none(), "{:?}", report.diagnostics);
        assert_eq!(
            report.data.expect("guard report").checks[0].status,
            "passed"
        );
    }
}
