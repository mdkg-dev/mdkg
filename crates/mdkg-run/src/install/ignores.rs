//! `mdkg install`'s hook-file ignore checks (G24) and the git reads it
//! makes of the checkout and the graph's tip.

use std::path::{Path, PathBuf};

use mdkg_api::GraphError;
use mdkg_api::skills::mirrors::tracked;
use mdkg_format::Code;
use mdkg_git as git;
use mdkg_session::RunError;
use mdkg_session::install::{Action, InstallReport, ignore, record};
use mdkg_session::projection;

fn graph_error(e: RunError) -> GraphError {
    e.into_graph_error()
}

/// The same prospective exclude lines for setup preview and the real sync.
pub(super) fn projection_exclusions(
    report: &InstallReport,
    synced: &projection::Projections,
) -> Vec<(String, String)> {
    let personal = crate::install::personal_hook_targets(synced);
    report
        .changes
        .iter()
        .filter(|c| match c.action {
            Action::Created => true,
            Action::Updated => !personal.contains(&c.path.as_str()),
            _ => false,
        })
        .filter_map(|c| ignore::exclude_pattern(&c.path).map(|l| (c.path.clone(), l)))
        .collect()
}

/// A private, exclusively created file lets Git apply planned patterns
/// without touching this clone's excludes, ignore file or undo records.
struct IgnoreProbe(PathBuf);

impl Drop for IgnoreProbe {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).ok();
    }
}

impl IgnoreProbe {
    fn new(lines: &[String]) -> Result<Self, GraphError> {
        use std::io::Write as _;
        let path =
            std::env::temp_dir().join(format!("mdkg-ignore-preview-{}", uuid::Uuid::now_v7()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
        let probe = Self(path);
        for line in lines {
            writeln!(file, "{line}")
                .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
        }
        Ok(probe)
    }

    fn check(&self, top: &Path, path: &str) -> Result<(bool, Option<String>), GraphError> {
        let mut config = std::ffi::OsString::from("core.excludesFile=");
        config.push(&self.0);
        let mut input = path.as_bytes().to_vec();
        input.push(0);
        let out = git::command(top)
            .arg("-c")
            .arg(config)
            .args(["check-ignore", "-v", "-z", "--stdin"])
            .run(Some(&input))
            .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
        if !out.status.success() && out.status.code() != Some(1) {
            // Git cannot classify a path below a symlink. As with the
            // real check, refuse the projection with the plain-path hint.
            return Ok((false, None));
        }
        // Verbose -z output is source, line number, pattern, path. A
        // negation matches successfully too, but does not ignore the file.
        let fields: Vec<_> = out.stdout.split(|b| *b == 0).collect();
        let Some(pattern) = fields.get(2).filter(|p| !p.is_empty()) else {
            return Ok((false, None));
        };
        let ignored = !pattern.starts_with(b"!");
        let rule = (!ignored).then(|| {
            fields[..3]
                .iter()
                .map(|f| String::from_utf8_lossy(f))
                .collect::<Vec<_>>()
                .join(":")
        });
        Ok((ignored, rule))
    }
}

pub(super) fn preview_professional_ignores(
    top: &Path,
    plan: &InstallReport,
    synced: &projection::Projections,
) -> Result<(), GraphError> {
    let planned = projection_exclusions(plan, synced);
    if planned.is_empty() {
        return Ok(());
    }
    let lines: Vec<_> = planned.iter().map(|(_, line)| line.clone()).collect();
    let probe = IgnoreProbe::new(&lines)?;
    for (path, _) in planned {
        if std::fs::symlink_metadata(top.join(&path)).is_ok() {
            continue;
        }
        let (ignored, rule) = probe.check(top, &path)?;
        if !ignored {
            let rule = rule.map_or_else(String::new, |r| format!(" ({r} re-includes it)"));
            return Err(GraphError::failure(
                Code::InstallUnmergeable,
                format!(
                    "{path} would be written, but git wouldn't ignore it{rule}, so `git \
                     add -A` would take it"
                ),
            )
            .with_hint("remove that rule, or choose another setup, then run install again"));
        }
    }
    Ok(())
}

/// G24: each hook file a sync of `synced` writes is ignored by default,
/// so a teammate without mdkg never inherits hooks that run it: in the
/// common `info/exclude` for the professional setup (no tracked file
/// changes), otherwise in this checkout's `.gitignore`, recorded in
/// `undo` like the files install writes, so `install --undo` puts it
/// back. A file git already tracks can't be ignored, so install says so
/// instead. A per-user hook file (Claude's `.claude/settings.local.json`)
/// install `created` goes in the common `info/exclude`, personal to the
/// clone, in either setup, its line owned as the professional ones are;
/// one it found keeps its ignore state (orchestrator #13444).
pub(super) fn ignore_hook_files(
    top: &Path,
    synced: &projection::Projections,
    professional: bool,
    undo: &Path,
    created: &[String],
    first: &[String],
) -> Result<Vec<String>, GraphError> {
    let mut notes = Vec::new();
    let common = git::common_dir(top)
        .and_then(std::fs::canonicalize)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
    let exclude = common.join("info").join("exclude");
    for target in crate::install::personal_hook_targets(synced) {
        let path = top.join(target);
        // Git can't say for a path under a linked folder: then what it
        // ignores, below, tells.
        if std::fs::symlink_metadata(&path).is_err() {
            continue;
        }
        // A tracked one keeps its state, but its hooks would reach
        // teammates with the next commit: said, as for shared files
        // (#14098). The professional setup never writes a tracked file.
        if tracked(top, &path).unwrap_or(false) {
            if !professional {
                notes.push(format!(
                    "{target} is tracked, so mdkg's hook entries in it are committed with it, and \
                 teammates without mdkg would run them; untrack it, or keep mdkg's hooks out of it"
                ));
            }
            continue;
        }
        let Some(line) = ignore::exclude_pattern(target) else {
            continue;
        };
        // Install's own file (created now, or by an earlier install that
        // stopped before this, as the record says) gets the line; one it
        // found keeps its ignore state, but a line already there (another
        // worktree's) is recorded as relied on, so that worktree's undo
        // leaves it (#13893).
        let ours =
            created.iter().any(|c| c == target) || record::created_by_install(top, undo, target);
        let held = ignore::excludes(&exclude, &line);
        if !ours && !held {
            continue;
        }
        let added =
            ignore::exclude_lines(top, &exclude, &[line], Some(undo)).map_err(graph_error)?;
        // What git makes of it: a .gitignore rule can re-include the
        // file, and git never ignores one under a linked folder.
        if !git_ignores(top, target) {
            notes.push(format!(
                "{target} holds mdkg's hooks, but git doesn't ignore it (a .gitignore rule \
                 re-includes it, or it's under a link): keep it out of commits"
            ));
        } else if !added.is_empty() || first.iter().any(|f| f == target) {
            notes.push(format!("{target} is ignored, in .git/info/exclude"));
        }
    }
    let mut ignored = Vec::new();
    for target in crate::install::hook_targets(synced) {
        let path = top.join(target);
        if !path.exists() {
            continue;
        }
        if tracked(top, &path)? {
            notes.push(format!(
                "{target} is tracked, so mdkg's hook entries in it are committed with it, and \
                 teammates without mdkg would run them; untrack it, or keep mdkg's hooks out of it"
            ));
            continue;
        }
        if !professional {
            ignored.push(target);
            continue;
        }
        let added = !ignore::exclude_lines(
            top,
            &common.join("info").join("exclude"),
            &[format!("/{target}")],
            Some(undo),
        )
        .map_err(graph_error)?
        .is_empty();
        // Git's own answer: a .gitignore negation beats the exclude line
        // (#14223).
        if !git_ignores(top, target) {
            notes.push(format!(
                "{target} holds mdkg's hooks, but git doesn't ignore it (a .gitignore rule \
                 re-includes it, or it's under a link): keep it out of commits"
            ));
        } else if added || first.iter().any(|f| f == target) {
            notes.push(format!("{target} is ignored, in .git/info/exclude"));
        }
    }
    let mut added = ignore::ignore_files(top, &ignored, Some(undo)).map_err(graph_error)?;
    // Ignored first, before the sync: reported here, as one line each.
    for t in &ignored {
        if first.iter().any(|f| f == t) && !added.iter().any(|a| a == t) {
            added.push((*t).to_owned());
        }
    }
    // Git's own answer, as in the other setups (#14328): a rule elsewhere
    // (a nested .gitignore's negation) can re-include the file.
    for t in &ignored {
        if !git_ignores(top, t) {
            notes.push(format!(
                "{t} holds mdkg's hooks, but git doesn't ignore it (a .gitignore rule \
                 re-includes it, or it's under a link): keep it out of commits"
            ));
        } else if added.iter().any(|a| a == t) {
            notes.push(format!("{t} is ignored, in .gitignore"));
        }
    }
    Ok(notes)
}

/// Before a sync writes them: each hook file of `synced` the sync will
/// write is ignored first, as [`ignore_hook_files`] would ignore it after,
/// so a crash between the two leaves nothing or an ignored file, never one
/// `git add -A` takes (orchestrator, #14098). A shared hook file counts
/// whether it's there or not, unless git tracks it; a per-user one only
/// when it isn't there yet; neither when `writes` says the sync leaves it
/// alone. A line left after a failed write can hide the user's own
/// existing file until `install --undo` takes it out (#14319 D1 (a)). The
/// targets it added a line for, which [`ignore_hook_files`] reports.
/// A dry run validates the planned patterns read-only and returns the
/// prospective targets instead of changing ignore files or records.
pub(super) fn ignore_hook_files_first(
    top: &Path,
    synced: &projection::Projections,
    professional: bool,
    undo: &Path,
    writes: &dyn Fn(&Path) -> bool,
    dry_run: bool,
) -> Result<Vec<String>, GraphError> {
    let common = git::common_dir(top)
        .and_then(std::fs::canonicalize)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
    let exclude = common.join("info").join("exclude");
    // A tracking probe that fails stops install before the sync, never
    // lets it write a file it couldn't ignore first (#14223).
    // A shared hook file the sync will write, there already or not, as
    // long as git doesn't track it (#14319 D1 (a)); a per-user one only
    // when it isn't there yet, since a found one keeps its ignore state
    // (#13444).
    let personal = crate::install::personal_hook_targets(synced);
    let to_come = |target: &str| -> Result<bool, GraphError> {
        let path = top.join(target);
        let absent = std::fs::symlink_metadata(&path).is_err();
        // A path the sync leaves alone (under a link in professional,
        // #13895) is no file of install's (#14492).
        Ok((absent || !personal.contains(&target)) && !tracked(top, &path)? && writes(&path))
    };
    let mut excluded = Vec::new();
    let mut ignored = Vec::new();
    for target in crate::install::hook_targets(synced)
        .into_iter()
        .chain(personal.iter().copied())
    {
        if !to_come(target)? {
            continue;
        }
        if professional || personal.contains(&target) {
            if let Some(line) = ignore::exclude_pattern(target) {
                excluded.push((target, line));
            }
        } else {
            ignored.push(target);
        }
    }
    let pending: Vec<_> = excluded
        .iter()
        .map(|(target, line)| (*target, line.clone()))
        .chain(ignored.iter().map(|target| (*target, format!("/{target}"))))
        .collect();
    if !pending.is_empty() {
        let lines: Vec<_> = pending.iter().map(|(_, line)| line.clone()).collect();
        let probe = IgnoreProbe::new(&lines)?;
        for (target, _) in &pending {
            if std::fs::symlink_metadata(top.join(target)).is_err() {
                let (ignored, rule) = probe.check(top, target)?;
                if !ignored {
                    return Err(hook_ignore_refusal(target, rule));
                }
            }
        }
    }
    if dry_run {
        return Ok(pending
            .into_iter()
            .map(|(target, _)| target.to_owned())
            .collect());
    }
    let mut first = Vec::new();
    for (target, line) in excluded {
        if !ignore::exclude_lines(top, &exclude, &[line], Some(undo))
            .map_err(graph_error)?
            .is_empty()
        {
            first.push(target.to_owned());
        }
    }
    first.extend(ignore::ignore_files(top, &ignored, Some(undo)).map_err(graph_error)?);
    // Git's own answer decides, in every setup, before any hook file is
    // made (#14381 E): a new one git still wouldn't ignore (a negation
    // re-includes it) is refused, naming the rule; an existing one is
    // warned about after the sync.
    for target in crate::install::hook_targets(synced)
        .into_iter()
        .chain(personal.iter().copied())
    {
        let path = top.join(target);
        let new = std::fs::symlink_metadata(&path).is_err();
        if new && writes(&path) && !tracked(top, &path)? && !git_ignores(top, target) {
            return Err(hook_ignore_refusal(target, overriding_rule(top, target)));
        }
    }
    Ok(first)
}

fn hook_ignore_refusal(target: &str, rule: Option<String>) -> GraphError {
    match rule {
        None => GraphError::failure(
            Code::InstallUnmergeable,
            format!(
                "{target} would hold mdkg's hooks, but git can't say it would ignore \
                 it (a link on its way, or no rule matches), so `git add -A` might \
                 take it"
            ),
        )
        .with_hint(format!(
            "make {target} a plain path in the worktree (no link on its way), or \
             choose another setup, then run install again"
        )),
        Some(rule) => GraphError::failure(
            Code::InstallUnmergeable,
            format!(
                "{target} would hold mdkg's hooks, but git wouldn't ignore it ({rule} \
                 re-includes it), so `git add -A` would take it"
            ),
        )
        .with_hint(format!(
            "remove that rule (or the negation re-including {target}), or choose another \
             setup, then run install again"
        )),
    }
}

/// The rule git matches `path` against last, as `source:line:pattern`
/// (`git check-ignore -v -n`): for a path git doesn't ignore, the
/// negation that re-includes it, if any.
fn overriding_rule(top: &Path, path: &str) -> Option<String> {
    let out = git::command(top)
        .args(["check-ignore", "-v", "-n", "--", path])
        .run(None)
        .ok()?;
    let line = String::from_utf8_lossy(&out.stdout).into_owned();
    let rule = line.split('\t').next()?.trim().to_owned();
    (!rule.is_empty() && rule != "::").then_some(rule)
}

/// Whether git ignores `path` in `top` as things are (`git check-ignore`,
/// which applies every rule and its negations); `false` when it can't say.
fn git_ignores(top: &Path, path: &str) -> bool {
    git::command(top)
        .args(["check-ignore", "-q", "--", path])
        .run(None)
        .is_ok_and(|o| o.status.success())
}

/// The paths `report` says install created.
pub(super) fn created(report: &InstallReport) -> Vec<String> {
    report
        .changes
        .iter()
        .filter(|c| c.action == Action::Created)
        .map(|c| c.path.clone())
        .collect()
}

/// Whether the graph's commit `at` holds `path`: a failed read is an
/// error, never taken for absence, which would publish over the file.
pub(super) fn at_tip_has(top: &Path, at: &str, path: &str) -> Result<bool, GraphError> {
    let out = git::command(top)
        .args(["ls-tree", "-z", "--name-only", at, "--", path])
        .run(None)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
    if !out.status.success() {
        return Err(GraphError::failure(
            Code::IoGitFailed,
            format!(
                "can't read {path} at the graph's tip: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(!out.stdout.is_empty())
}

/// A git command's output in `top`, as it printed it; `None` when it fails.
pub(super) fn git_stdout(top: &Path, args: &[&str]) -> Option<String> {
    git::command(top)
        .args(args)
        .run(None)
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
}
