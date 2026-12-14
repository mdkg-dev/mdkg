//! Whether the skill mirrors (`.agents/skills/`, `.claude/skills/`) match
//! `.mdkg/skills/`, as `skills.validate` and `doctor` report it, and the
//! install rule the ref-mode plan shares: what the professional setup
//! leaves alone.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::git;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{Config, GraphError};
use mdkg_session::install::skill_md;

use super::{Folder, SKILLS_DIR, committed_folder_link, has_dir, is_slug, rel, source_folders};
use crate::leases::graph::{RefMode, graph_error};

/// Each mirror's list of the skills mdkg put there (0.6.0's format).
const MANAGED_FILE: &str = mdkg_session::install::mirrors::MANAGED_LIST;

/// How deep a skill folder is read, and how many files: a skill is a few
/// files, so anything past these is refused, never read without end.
const MAX_DEPTH: usize = 16;
const MAX_FILES: usize = 10_000;

/// Every file under a folder, relative to it, without following links;
/// `None` when the folder isn't there or holds more than a skill should.
fn files_under(dir: &Path) -> Option<BTreeSet<PathBuf>> {
    fn walk(base: &Path, dir: &Path, depth: usize, out: &mut BTreeSet<PathBuf>) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let t = entry.file_type().ok()?;
            let path = entry.path();
            if t.is_dir() {
                walk(base, &path, depth + 1, out)?;
            } else {
                // Files and links alike: a link in a mirror is drift too.
                out.insert(path.strip_prefix(base).ok()?.to_path_buf());
                if out.len() > MAX_FILES {
                    return None;
                }
            }
        }
        Some(())
    }
    if !has_dir(dir) {
        return None;
    }
    let mut out = BTreeSet::new();
    walk(dir, dir, 0, &mut out)?;
    Some(out)
}

/// A regular file's size for drift comparison. Sync never writes symlinks.
fn regular_len(path: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then_some(meta.len())
}

/// A regular file's bytes for drift comparison.
fn regular_bytes(path: &Path) -> Option<Vec<u8>> {
    regular_len(path)?;
    std::fs::read(path).ok()
}

/// The most read when inspecting a skill mirror's `.mdkg-managed.json`.
const MANAGED_FILE_CAP: u64 = 1 << 20;

/// The skills a mirror's `.mdkg-managed.json` lists, if it is a plain regular
/// file of at most [`MANAGED_FILE_CAP`] bytes (opened with `O_NOFOLLOW` and
/// `O_NONBLOCK` so symlinks are never followed and FIFOs never hang doctor).
fn managed(base: &Path, target: &str) -> Option<Vec<String>> {
    use mdkg_session::install::at::{Links, Tree, open_file};
    use std::ffi::OsStr;
    use std::io::Read as _;

    let tree = Tree::open(base).ok()?;
    let links = if matches!(
        Path::new(target)
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .as_slice(),
        [".agents", "skills"] | [".claude", "skills"]
    ) {
        Links::Allowed
    } else {
        Links::Never
    };
    let folder = tree.folder(Path::new(target), false, links).ok()?;
    let file = open_file(&folder.fd, OsStr::new(MANAGED_FILE)).ok()?;
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= MANAGED_FILE_CAP)
    {
        return None;
    }
    let mut text = String::new();
    file.take(MANAGED_FILE_CAP + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MANAGED_FILE_CAP {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(
        v.get("managed_slugs")?
            .as_array()?
            .iter()
            .filter_map(|s| s.as_str().map(String::from))
            .collect(),
    )
}

/// Whether each mirror matches `.mdkg/skills/`: read-only, warnings only
/// (a mirror is a copy, so `skills sync` fixes all of these, and `install`
/// in ref mode, where the mirrors are in the checkout). `root` is the
/// graph's files: in ref mode (`mode`) the graph ref's cache.
pub fn mirror_check(
    root: &Path,
    mode: Option<&RefMode>,
    config: &Config,
    only: Option<&str>,
) -> Vec<Diagnostic> {
    let plan = mode.map(|m| skill_mirror_plan(&m.checkout, root, None));
    let base = mode.map_or(root, |m| m.checkout.as_path());
    mirror_check_with(root, base, mode.is_some(), config, only, plan)
}

/// Read-only ref-mode mirror check against a disposable snapshot of `tip`
/// (used by `doctor`, which never binds or mutates the shared graph cache).
pub fn mirror_check_ref(
    top: &Path,
    snapshot: &Path,
    tip: &str,
    config: &Config,
) -> Vec<Diagnostic> {
    let plan = Some(skill_mirror_plan(top, snapshot, Some(tip)));
    mirror_check_with(snapshot, top, true, config, None, plan)
}

fn mirror_check_with(
    root: &Path,
    base: &Path,
    ref_mode: bool,
    config: &Config,
    only: Option<&str>,
    plan: Option<Result<mdkg_session::install::mirrors::SkillPreview, GraphError>>,
) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    // The mirrors are compared with what sync projects them from, their
    // includes filled from the same graph.
    let mut source = match super::source(root, ref_mode) {
        Ok(s) => s,
        Err(e) => return vec![*e.diagnostic],
    };
    let sources: Vec<Folder> = match source_folders(&source) {
        Ok(f) => f
            .into_iter()
            .filter(|f| is_slug(&f.slug) && only.is_none_or(|o| o == f.slug))
            .collect(),
        Err(_) => return diags,
    };
    if let Some(committed) = &source.committed {
        use mdkg_session::install::source::SkillBlob;

        diags.extend(
            committed
                .linked_folders
                .iter()
                .filter(|slug| only.is_none_or(|o| o == slug.as_str()))
                .map(|slug| committed_folder_link(slug, Code::SkillMirrorDrift, Severity::Warning)),
        );
        for folder in &sources {
            for (path, blob) in &committed.folders[&folder.slug] {
                if matches!(blob, SkillBlob::Symlink) {
                    diags.push(
                        Diagnostic::warning(
                            Code::SkillMirrorDrift,
                            "the committed file is a symlink and isn't mirrored",
                        )
                        .at(rel(root, &folder.dir.join(path)), None),
                    );
                }
            }
        }
    }
    let planned_under = |prefix: &str| matches!(&plan, Some(Ok(p)) if p.changes.iter().any(|c| c.path.starts_with(prefix)));
    // What install does with a mirror depends on the setup: personal and
    // local overwrite it, professional leaves tracked and linked mirrors
    // alone. The ref-mode hint says both rather than promise either.
    let (fix, drift_fix) = if ref_mode {
        let fix = format!(
            "run `{BIN} install` to copy the graph ref's skills over the mirrors; it replaces \
             edits made in a mirror, so commit or set those aside first, and in professional \
             setup it leaves tracked and linked mirrors alone, so copy those yourself"
        );
        (fix.clone(), fix)
    } else {
        (
            format!("run `{BIN} skills sync`"),
            format!("edit the .mdkg/skills copy, then run `{BIN} skills sync`"),
        )
    };
    let real_roots: Vec<PathBuf> = config
        .skill_mirror_targets
        .iter()
        .map(|t| base.join(t))
        .filter(|d| has_dir(d))
        .filter_map(|d| std::fs::canonicalize(d).ok())
        .collect();
    for target in &config.skill_mirror_targets {
        let dir = base.join(target);
        if !has_dir(&dir) {
            // A mirror folder may be a link to another mirror folder
            // (`.claude/skills -> ../.agents/skills`), the one link install
            // keeps; a link anywhere else isn't a mirror install manages.
            let linked = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink());
            let to_mirror =
                linked && std::fs::canonicalize(&dir).is_ok_and(|t| real_roots.contains(&t));
            if linked && !to_mirror {
                diags.push(
                    Diagnostic::warning(
                        Code::SkillMirrorMissing,
                        "skill mirror folder is a link to a folder that isn't another mirror",
                    )
                    .at(target.clone(), None)
                    .with_hint(format!(
                        "replace the link with a folder or a link to another mirror folder, \
                         then {fix}"
                    )),
                );
                continue;
            }
            if !to_mirror {
                if !sources.is_empty() {
                    diags.push(
                        Diagnostic::warning(
                            Code::SkillMirrorMissing,
                            "skill mirror folder is missing",
                        )
                        .at(target.clone(), None)
                        .with_hint(fix.clone()),
                    );
                }
                continue;
            }
        }
        // SKILL.md is compared with what this mirror's harnesses get, its
        // includes filled from the graph.
        let harnesses = skill_md::mirror_harnesses(base, target);
        // In ref mode the verdicts on each mirror's content come from the
        // plan (below), so they match what install does in this setup.
        for s in sources.iter().filter(|_| !ref_mode) {
            let mirror = dir.join(&s.slug);
            let shown = rel(base, &mirror);
            let committed = source.committed.as_ref().map(|c| &c.folders[&s.slug]);
            let want = match committed {
                Some(files) => Some(files.keys().cloned().collect()),
                None => files_under(&s.dir),
            };
            let Some(want) = want else {
                continue;
            };
            let Some(have) = files_under(&mirror) else {
                diags.push(
                    Diagnostic::warning(Code::SkillMirrorDrift, "the mirror lacks this skill")
                        .at(shown, None)
                        .with_hint(fix.clone()),
                );
                continue;
            };
            let limit = config.limits.max_file_bytes;
            let mut oversized = None;
            let differs = want != have
                || want.iter().any(|f| {
                    let source_file = s.dir.join(f);
                    let mirror_file = mirror.join(f);
                    let skill_md = f == Path::new("SKILL.md");
                    if !skill_md {
                        let expected_len = match committed {
                            Some(files) => files[f].bytes().map(|bytes| bytes.len() as u64),
                            None => regular_len(&source_file),
                        };
                        let actual_len = regular_len(&mirror_file);
                        if expected_len.is_some_and(|len| len > limit) {
                            oversized = Some(rel(root, &source_file));
                            return true;
                        }
                        if actual_len.is_some_and(|len| len > limit) {
                            oversized = Some(rel(base, &mirror_file));
                            return true;
                        }
                        if expected_len.is_none() || expected_len != actual_len {
                            return true;
                        }
                    }
                    let worktree_bytes;
                    let expected = match committed {
                        Some(files) => files[f].bytes(),
                        None => {
                            worktree_bytes = regular_bytes(&source_file);
                            worktree_bytes.as_deref()
                        }
                    };
                    let Some(expected) = expected else {
                        return true;
                    };
                    let Some(actual) = regular_bytes(&mirror_file) else {
                        return true;
                    };
                    if skill_md {
                        skill_md::project(
                            &skill_md::fill(expected, &mut source.graph).0,
                            &harnesses,
                        ) != actual
                    } else {
                        expected != actual
                    }
                });
            if let Some(path) = oversized {
                diags.push(
                    Diagnostic::warning(
                        Code::SkillMirrorDrift,
                        format!("the skill asset is over index.limits.max_file_bytes ({limit})"),
                    )
                    .at(path, None)
                    .with_hint(drift_fix.clone()),
                );
            } else if differs {
                diags.push(
                    Diagnostic::warning(
                        Code::SkillMirrorDrift,
                        "the mirrored skill differs from its source in .mdkg/skills",
                    )
                    .at(shown, None)
                    .with_hint(drift_fix.clone()),
                );
            }
        }
        if only.is_none() {
            match managed(base, target) {
                // In ref mode the plan rewrites a missing manifest.
                None if ref_mode => {}
                None => diags.push(
                    Diagnostic::warning(
                        Code::SkillMirrorManifestMissing,
                        "skill mirror manifest is missing",
                    )
                    .at(rel(base, &dir.join(MANAGED_FILE)), None)
                    .with_hint(fix.clone()),
                ),
                Some(slugs) => {
                    for slug in slugs {
                        let shown = rel(base, &dir.join(&slug));
                        // A retired skill the plan removes is reported from
                        // the plan; one it can't remove (it holds a link)
                        // still is, here.
                        if is_slug(&slug)
                            && !sources.iter().any(|s| s.slug == slug)
                            && !source
                                .committed
                                .as_ref()
                                .is_some_and(|c| c.linked_folders.contains(&slug))
                            && has_dir(&dir.join(&slug))
                            && !planned_under(&format!("{shown}/"))
                        {
                            let (message, hint) = if ref_mode {
                                (
                                    "a mirrored skill whose source is gone, which install leaves in place",
                                    format!("remove {shown} yourself"),
                                )
                            } else {
                                ("a mirrored skill whose source is gone", fix.clone())
                            };
                            diags.push(
                                Diagnostic::warning(Code::SkillMirrorStale, message)
                                    .at(shown, None)
                                    .with_hint(hint),
                            );
                        }
                    }
                }
            }
        }
    }
    if let Some(plan) = plan {
        diags.extend(planned_verdicts(plan, only, &fix));
    }
    diags
}

/// Whether an install planner note is about the skill `slug`: it names the
/// skill's source folder `.mdkg/skills/<slug>` as a whole path component, so
/// `workflow` never matches `mdkg-workflow`'s notes.
fn note_names_skill(note: &str, slug: &str) -> bool {
    let folder = format!("{SKILLS_DIR}/{slug}");
    note.match_indices(&folder).any(|(at, _)| {
        let before = note[..at].chars().next_back();
        let after = note[at + folder.len()..].chars().next();
        !matches!(before, Some(c) if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
            && matches!(after, None | Some('/' | ' ' | ',' | ':' | ')'))
    })
}

/// Ref mode's mirror verdicts: install's own skill plan for this setup
/// ([`skill_mirror_plan`]), as warnings for what install would change and
/// notes for what it leaves alone. `only` keeps one skill's files.
fn planned_verdicts(
    plan: Result<mdkg_session::install::mirrors::SkillPreview, GraphError>,
    only: Option<&str>,
    fix: &str,
) -> Vec<Diagnostic> {
    let plan = match plan {
        Ok(plan) => plan,
        Err(e) => {
            return vec![
                Diagnostic::warning(
                    Code::SkillMirrorDrift,
                    format!(
                        "can't plan the skill mirrors as install would: {}",
                        e.diagnostic.message
                    ),
                )
                .with_hint(fix.to_owned()),
            ];
        }
    };
    // One skill's files: those in its folder right below a mirror root, never
    // a path that only mentions the slug.
    let wanted = |path: &str| {
        only.is_none_or(|slug| {
            plan.mirrors
                .iter()
                .any(|m| path.starts_with(&format!("{m}/{slug}/")))
        })
    };
    let mut diags = Vec::new();
    for c in plan.changes.iter().filter(|c| wanted(&c.path)) {
        let (code, message) = match (c.action, c.path.ends_with(MANAGED_FILE)) {
            (_, true) => (
                Code::SkillMirrorManifestMissing,
                "install would rewrite this skill mirror manifest",
            ),
            (mdkg_session::install::Action::Created, _) => (
                Code::SkillMirrorDrift,
                "the mirror lacks this file; install would create it",
            ),
            (mdkg_session::install::Action::Removed, _) => (
                Code::SkillMirrorStale,
                "a mirrored file whose source is gone; install would remove it",
            ),
            _ => (
                Code::SkillMirrorDrift,
                "the mirrored file differs from the graph ref's skill; install would update it",
            ),
        };
        diags.push(
            Diagnostic::warning(code, message)
                .at(c.path.clone(), None)
                .with_hint(fix.to_owned()),
        );
    }
    // What the planner skips and why (a secret-named file, a link), so a
    // clean verdict never hides a file left out.
    for note in plan
        .notes
        .iter()
        .filter(|n| only.is_none_or(|slug| note_names_skill(n, slug)))
    {
        diags.push(Diagnostic::new(
            Code::SkillMirrorDrift,
            mdkg_format::Severity::Info,
            format!("install's skill plan: {note}"),
        ));
    }
    for path in plan.left_alone.iter().filter(|p| wanted(p)) {
        diags.push(
            Diagnostic::new(
                Code::SkillMirrorDrift,
                mdkg_format::Severity::Info,
                "install leaves this mirror file alone in this setup (the repository tracks it, or it's a link); copy the graph ref's version yourself",
            )
            .at(path.clone(), None),
        );
    }
    diags
}

/// What install would do to the skill mirrors of the ref-mode clone at `top`,
/// from its graph cache `cache`, for the projections listed at the tip and
/// with the setup's own keep rule: the plan install itself runs, for
/// `skills validate`.
fn skill_mirror_plan(
    top: &Path,
    cache: &Path,
    committed_tip: Option<&str>,
) -> Result<mdkg_session::install::mirrors::SkillPreview, GraphError> {
    use crate::setup::{Setup, inferred};
    let graph = mdkg_graph::graphref::resolve(top).map_err(|e| graph_error(e.code, e.message))?;
    let professional = inferred(top, graph.as_ref()) == Setup::Professional;
    let projections = mdkg_session::projection::Projections::read(cache)
        .map_err(mdkg_session::RunError::into_graph_error)?;
    let keep = |path: &Path| !professional || professional_keeps(top, path);
    match committed_tip {
        Some(tip) => {
            let mut committed = skill_md::Graph::committed(top, tip);
            mdkg_session::install::mirrors::preview_skill_mirrors_with_graph(
                cache,
                top,
                &projections,
                &keep,
                &mut committed,
            )
        }
        None => {
            mdkg_session::install::mirrors::preview_skill_mirrors(cache, top, &projections, &keep)
        }
    }
    .map_err(mdkg_session::RunError::into_graph_error)
}

/// The professional setup leaves tracked, linked and unrepresentable
/// paths alone. Both setup preflight and the eventual sync use this rule.
pub fn professional_keeps(top: &Path, path: &Path) -> bool {
    let full_folder = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && std::fs::read_dir(path).map_or(true, |mut d| d.next().is_some());
    !full_folder
        && !linked_on_the_way(top, path)
        && path
            .strip_prefix(top)
            .ok()
            .and_then(|r| r.to_str())
            .filter(|r| !r.contains('\\'))
            .and_then(mdkg_session::install::ignore::exclude_pattern)
            .is_some()
        && matches!(tracked(top, path), Ok(false))
}

/// Whether a folder or the file itself on the way from `top` to `path` is
/// a link (or can't be read): what's written there lands elsewhere.
fn linked_on_the_way(top: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(top) else {
        return true;
    };
    let mut at = top.to_path_buf();
    for part in rel.components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

/// Whether git tracks `path` in `top`'s index, compared without case: a
/// case-folding disk makes `readme.md` `README.md`.
pub fn tracked(top: &Path, path: &Path) -> Result<bool, GraphError> {
    let rel = path.strip_prefix(top).unwrap_or(path);
    // The filesystem may take another spelling for the same file than git's
    // case folding does (`ſ` for `s` on APFS): the name the file is stored
    // under is asked about too.
    match stored_name(top, rel) {
        Err(()) => return Ok(true),
        Ok(Some(stored)) if stored != rel && tracked_as(top, &stored)? => return Ok(true),
        Ok(_) => {}
    }
    tracked_as(top, rel)
}

/// The name `rel` is stored under in `top`, one component at a time, as
/// the folder lists it: the entry that's the same file (device and
/// inode). `None` when it's not there, or can't be read.
#[cfg(unix)]
/// `Err` when it can't be told (a read failed, or no entry is the file): the
/// caller then takes the file for tracked, never for untracked.
#[cfg(unix)]
fn stored_name(top: &Path, rel: &Path) -> Result<Option<PathBuf>, ()> {
    use std::os::unix::fs::MetadataExt as _;
    let mut dir = top.to_path_buf();
    let mut stored = PathBuf::new();
    for part in rel.components() {
        let want = match std::fs::symlink_metadata(dir.join(part)) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        let mut found = None;
        for entry in std::fs::read_dir(&dir).map_err(drop)? {
            let entry = entry.map_err(drop)?;
            let m = std::fs::symlink_metadata(entry.path()).map_err(drop)?;
            if m.dev() == want.dev() && m.ino() == want.ino() {
                found = Some(entry.file_name());
                break;
            }
        }
        let name = found.ok_or(())?;
        dir.push(&name);
        stored.push(&name);
    }
    Ok(Some(stored))
}

#[cfg(not(unix))]
fn stored_name(_top: &Path, _rel: &Path) -> Result<Option<PathBuf>, ()> {
    Ok(None)
}

fn tracked_as(top: &Path, rel: &Path) -> Result<bool, GraphError> {
    // Always without case: no setting is read (a failed read must never make
    // a tracked file look untracked), and on a case-sensitive disk a case
    // alias only leaves a file alone.
    let out = git::command(top)
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(format!(":(literal,icase){}", rel.to_string_lossy()))
        .run(None)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
    match out.status.code() {
        Some(0) => Ok(true),
        // `--error-unmatch`'s answer for a path the index doesn't hold.
        Some(1) => Ok(false),
        _ => Err(GraphError::failure(
            Code::IoGitFailed,
            format!(
                "can't tell whether git tracks {}: {}",
                rel.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_names_a_skill_only_by_its_whole_folder() {
        let wf = ".mdkg/skills/mdkg-workflow/template.env.example is a secret file, so it isn't mirrored.";
        assert!(note_names_skill(wf, "mdkg-workflow"));
        assert!(!note_names_skill(wf, "workflow"));
        assert!(!note_names_skill(wf, "skills"));
        assert!(!note_names_skill(wf, "mdkg"));
        let unread =
            ".mdkg/skills/workflow can't be read (denied), so it isn't mirrored as a skill.";
        assert!(note_names_skill(unread, "workflow"));
        assert!(!note_names_skill(unread, "work"));
    }
}
