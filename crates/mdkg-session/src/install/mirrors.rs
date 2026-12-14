//! The skill mirrors: each `.mdkg/skills/<name>/` mirrored to the enabled
//! mirror folders ([`skills`]), each mirror's managed list, and `mdkg
//! skills sync` ([`sync_skills`]), applied and recorded for `install
//! --undo` as install applies them.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::apply::{
    check_undo_lock_writable, execute, hash_of, open_undo_lock, undo_lock_failed, unplanned_entry,
};
use super::record::{canonical_root, load_manifest};
use super::source::{CommittedSkills, SkillBlob, private_skills_state, skills_source};
use super::{
    Action, CODE_CONFLICT, CODE_READ, Change, InstallReport, Op, Planned, at, file_error,
    files_under, locate, plan_text, pretty, read_at, read_text, rel, same_file, sha256, skill_md,
    tree, unmergeable,
};
use crate::error::RunError;
use crate::projection::Projections;

/// Mirrors each `.mdkg/skills/<name>/` into the two skill folders: SKILL.md
/// projected for the mirror's harnesses, and each file's mode kept by
/// [`skill_md::mirrored_mode`]: exec bits included for skills of `origin`
/// [`skill_md::Origin::Own`], and only on declared scripts for skills
/// from elsewhere, which include a skill folder that is a repository of
/// its own (a `.git` at its top: a clone or a submodule). A skill is a folder with a
/// SKILL.md. Mirror files that no longer exist in the source are
/// removed, but only inside skills the source still has, so a skill someone
/// installed by hand is never touched.
/// The skills of `from`'s graph (the checkout, or in ref mode the graph
/// cache), mirrored into the mirrors of `root`, their includes filled from
/// `graph`.
pub fn skills(
    from: &Path,
    root: &Path,
    notes: &mut Vec<String>,
    mirrors: &[&str],
    graph: &mut skill_md::Graph,
    origin: skill_md::Origin,
) -> Result<Vec<Planned>, RunError> {
    let source = from.join(".mdkg").join("skills");
    // The source folder's real path, resolved before anything is listed;
    // its skills and their files are listed and read below it by handle,
    // with no link followed.
    let Some(real) = source_root(from) else {
        return Ok(Vec::new());
    };
    let tree = tree(from)?;
    let cant = |e| file_error(CODE_READ, from, &source, "list", e);
    let base = match tree.folder(&real, false, at::Links::Never) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(cant(e)),
    };
    let names = source_names(&base, notes).map_err(cant)?;
    #[cfg(any(test, feature = "__test-points"))]
    super::test_points::fire("names");
    let mut listed: Vec<(String, Vec<PathBuf>)> = Vec::new();
    // Skills that are a repository of their own (a clone or a submodule,
    // with a `.git` at the skill's top): another repository's code, so
    // they mirror as [`skill_md::Origin::Other`] whatever `origin` says.
    let mut own_repository = BTreeSet::new();
    for (name, raw) in names {
        // Opened again one at a time, closed once listed: a handle kept
        // per skill ran out of descriptors (review of 2d679cd).
        let files = at::child(&base, &raw)
            .and_then(|folder| {
                if at::entries(&folder)?
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case(".git"))
                {
                    own_repository.insert(name.clone());
                }
                source_files(&folder, Path::new(""), 0)
            })
            .map_err(|e| file_error(CODE_READ, from, &source.join(&name), "list", e))?;
        listed.push((name, files));
    }
    #[cfg(any(test, feature = "__test-points"))]
    super::test_points::fire("listed");
    // What the path names now must be what was listed: a source swapped
    // for a link meanwhile is refused, not read where it led.
    if source_root(from).as_ref() != Some(&real) {
        return Err(unmergeable(
            from,
            &source,
            "changed while install listed it (it leads somewhere else now)",
        )
        .with_hint("leave the project's links alone while install runs, then run install again"));
    }
    // Each file read once. A secret is never mirrored, wherever the source
    // really is: a mirror loses the name that marks it (`.env/prod/db.txt`
    // becomes `.agents/skills/prod/db.txt`). Nor is a file with other hard
    // links, which could be a secret's under another name. Both are
    // skipped, with a note.
    let canon =
        fs::canonicalize(from).map_err(|e| file_error(CODE_READ, from, from, "resolve", e))?;
    //
    // A skipped SKILL.md skips the whole skill: its mirror keeps its earlier
    // copies, as for a linked SKILL.md, except of secret files, which are
    // removed. A file skipped for its hard links keeps its earlier mirror
    // copy too (a `cp -al` snapshot of `.mdkg` links every file), while a
    // secret's is removed.
    let mut read = Vec::new();
    for (name, files) in listed {
        let shown_of = |f: &Path| crate::digest::clean(&rel(from, &source.join(&name).join(f)));
        let secret_at = |f: &Path| {
            super::secret::is_secret_at(&canon, &real.join(&name).join(f).to_string_lossy())
        };
        // SKILL.md first: whether the skill is mirrored at all.
        let skill_md = Path::new("SKILL.md");
        let skipped = if secret_at(skill_md) {
            notes.push(format!(
                "{} is a secret file, so the skill isn't mirrored (an earlier copy of it, or of \
                 any secret file in it, is removed; undo puts it back).",
                shown_of(skill_md)
            ));
            true
        } else {
            let (_, _, links) = read_source(
                from,
                &real.join(&name).join(skill_md),
                &source.join(&name).join(skill_md),
            )?;
            if links > 1 {
                notes.push(format!(
                    "{} has other hard links (one could be a secret), so the skill isn't \
                     mirrored (its earlier copies stay, but a secret file's is removed): make it \
                     a plain copy to mirror it.",
                    shown_of(skill_md)
                ));
            }
            links > 1
        };
        let mut kept = Vec::new();
        let mut held = Vec::new();
        for f in files {
            let shown = shown_of(&f);
            let real_at = real.join(&name).join(&f);
            if secret_at(&f) {
                if !skipped {
                    notes.push(format!(
                        "{shown} is a secret file, so it isn't mirrored (an earlier copy is \
                         removed; undo puts it back)."
                    ));
                }
                continue;
            }
            if skipped {
                held.push(f);
                continue;
            }
            let (bytes, mode, links) = read_source(from, &real_at, &source.join(&name).join(&f))?;
            if links > 1 {
                notes.push(format!(
                    "{shown} has other hard links (one could be a secret), so it isn't \
                     mirrored (an earlier copy stays): make it a plain copy to mirror it."
                ));
                held.push(f);
                continue;
            }
            kept.push((f, bytes, mode));
        }
        let origin = if own_repository.contains(&name) {
            skill_md::Origin::Other
        } else {
            origin
        };
        read.push(MirrorSkill {
            name,
            files: kept,
            held,
            origin,
        });
    }
    plan_mirrors(root, mirrors, read, graph, notes)
}

struct MirrorSkill {
    name: String,
    files: Vec<SourceFile>,
    held: Vec<PathBuf>,
    origin: skill_md::Origin,
}

fn plan_mirrors(
    root: &Path,
    mirrors: &[&str],
    mut skills: Vec<MirrorSkill>,
    graph: &mut skill_md::Graph,
    notes: &mut Vec<String>,
) -> Result<Vec<Planned>, RunError> {
    let skill_md_path = Path::new("SKILL.md");
    // Fill includes once, from the same graph as these skills.
    for skill in &mut skills {
        if let Some((_, bytes, _)) = skill.files.iter_mut().find(|(f, _, _)| f == skill_md_path) {
            let (filled, unfilled) = skill_md::fill(bytes, graph);
            let name = crate::digest::clean(&skill.name);
            for (include, why) in unfilled {
                notes.push(format!(
                    ".mdkg/skills/{name}/SKILL.md line {}: the include of {}#{} isn't filled ({why}); the \
                     mirrors keep the marker.",
                    include.line, include.node, include.section
                ));
            }
            *bytes = filled;
        }
    }
    let mut plan = Vec::new();
    for mirror in mirrors {
        let harnesses = skill_md::mirror_harnesses(root, mirror);
        for MirrorSkill {
            name,
            files: source_files,
            held,
            origin,
        } in &skills
        {
            let declared = source_files
                .iter()
                .find(|(f, _, _)| f == skill_md_path)
                .map(|(_, bytes, _)| skill_md::declared_scripts(bytes))
                .unwrap_or_default();
            // What this mirror gets: SKILL.md in its harnesses' words, and
            // each file's exec bit by its origin.
            let files: Vec<SourceFile> = source_files
                .iter()
                .map(|(f, bytes, mode)| {
                    let bytes = if f == skill_md_path {
                        skill_md::project(bytes, &harnesses)
                    } else {
                        bytes.clone()
                    };
                    (
                        f.clone(),
                        bytes,
                        skill_md::mirrored_mode(*mode, f, &declared, *origin),
                    )
                })
                .collect();
            let files = &files;
            let wanted: Vec<PathBuf> = files.iter().map(|(f, _, _)| f.clone()).collect();
            let to = root.join(mirror).join(name);
            // Before the stale pass lists it: a mirror folder linked
            // elsewhere would make that folder's files stale.
            refuse_mirror_link(root, &to)?;
            for (f, bytes, want_mode) in files {
                let (bytes, want_mode) = (bytes.clone(), *want_mode);
                let dest = to.join(f);
                let at = locate(root, &dest, true)?;
                let action = match fs::symlink_metadata(&dest) {
                    // A folder where the file goes: it's removed first.
                    Ok(m) if m.is_dir() => {
                        plan.push(Planned {
                            path: dest.clone(),
                            action: Action::Removed,
                            op: Op::RemoveDir,
                            at: locate(root, &dest, false)?,
                        });
                        Action::Created
                    }
                    Ok(_) => match read_at(root, &dest, &at)? {
                        Some((old, m)) if old == bytes && m == want_mode => Action::Unchanged,
                        Some(_) => Action::Updated,
                        None => Action::Created,
                    },
                    // Not there, or under a file that the stale-file pass
                    // below removes first.
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        Action::Created
                    }
                    Err(e) => return Err(file_error(CODE_READ, root, &dest, "read", e)),
                };
                let op = if action == Action::Unchanged {
                    Op::Keep
                } else {
                    Op::Write(bytes, want_mode)
                };
                plan.push(Planned {
                    path: dest,
                    action,
                    op,
                    at,
                });
            }
            // Includes a file where a folder now goes (`reference` when the
            // source has `reference/a.md`).
            let stale: Vec<PathBuf> = files_under(&to, false)
                .into_iter()
                .filter(|f| !wanted.contains(f) && !held.contains(f))
                .collect();
            // A stale name and a wanted one can be one file on disk: a
            // renamed `Reference.md` and `reference.md` on a case-insensitive
            // disk, or two Unicode spellings of `café.md` on APFS. Removing
            // the old name deletes it, so the wanted one is written again
            // afterwards. When a folder's name changed that way (`Dir/` to
            // `dir/`), the old folder is removed and every wanted file in the
            // new one is written again, so the mirror takes the new name
            // (orchestrator, 2026-10-21). What counts is the disk, not the
            // names: on a case-sensitive disk `Dir/` and `dir/` are two
            // folders, and only the stale files go.
            let mut rewrite: Vec<PathBuf> = Vec::new();
            for old in &stale {
                let depth = old.components().count();
                for f in wanted.iter().filter(|w| {
                    w.components().count() == depth && same_file(&to.join(old), &to.join(w))
                }) {
                    rewrite.push(f.clone());
                    let (a, b): (Vec<_>, Vec<_>) =
                        (old.components().collect(), f.components().collect());
                    if let Some(d) =
                        (0..a.len().min(b.len()).saturating_sub(1)).find(|&i| a[i] != b[i])
                    {
                        let old_dir: PathBuf = a[..=d].iter().collect();
                        let new_dir: PathBuf = b[..=d].iter().collect();
                        let gone = to.join(&old_dir);
                        // Only when the folders themselves are one: two
                        // hard-linked files in different folders aren't.
                        if same_file(&gone, &to.join(&new_dir))
                            && !plan
                                .iter()
                                .any(|p| p.path == gone && matches!(p.op, Op::RemoveDir))
                        {
                            plan.push(Planned {
                                at: locate(root, &gone, false)?,
                                path: gone,
                                action: Action::Removed,
                                op: Op::RemoveDir,
                            });
                            rewrite
                                .extend(wanted.iter().filter(|w| w.starts_with(&new_dir)).cloned());
                        }
                    }
                }
            }
            for f in rewrite {
                let dest = to.join(&f);
                if let Some(p) = plan
                    .iter_mut()
                    .find(|p| p.path == dest && matches!(p.op, Op::Keep))
                    && let Some((_, bytes, m)) = files.iter().find(|(g, _, _)| *g == f)
                {
                    p.action = Action::Updated;
                    p.op = Op::Write(bytes.clone(), *m);
                }
            }
            for stale in stale {
                let path = to.join(&stale);
                plan.push(Planned {
                    at: locate(root, &path, false)?,
                    path,
                    action: Action::Removed,
                    op: Op::Remove,
                });
            }
        }
    }
    Ok(plan)
}

/// Plans mirrors and managed lists from committed files. Links count as
/// present for retirement checks, so skipping them leaves existing skills in place.
fn plan_committed_skills(
    source: &CommittedSkills,
    root: &Path,
    mirrors: &[&str],
    graph: &mut skill_md::Graph,
    notes: &mut Vec<String>,
) -> Result<Vec<Planned>, RunError> {
    let mut present = source.linked_folders.clone();
    let mut names = Vec::new();
    let mut skills = Vec::new();
    for name in &source.linked_folders {
        let name = crate::digest::clean(name);
        notes.push(format!(
            ".mdkg/skills/{name} is a committed symlink and isn't mirrored."
        ));
    }
    let skill_md_path = Path::new("SKILL.md");
    for (name, files) in &source.folders {
        if !files.keys().any(|path| path.starts_with(skill_md_path)) {
            continue;
        }
        present.insert(name.clone());
        let shown = crate::digest::clean(name);
        match files.get(skill_md_path) {
            Some(SkillBlob::Regular { .. }) => names.push(name.clone()),
            Some(SkillBlob::Symlink) => {
                notes.push(format!(
                    ".mdkg/skills/{shown}/SKILL.md is a committed symlink, so the skill isn't mirrored."
                ));
                continue;
            }
            None => continue,
        }
        let mut kept = Vec::new();
        for (path, blob) in files {
            let rel = format!(".mdkg/skills/{name}/{}", path.display());
            let shown = crate::digest::clean(&rel);
            if path.components().count() > MAX_SKILL_DEPTH + 1 {
                return Err(RunError::failure(
                    CODE_READ,
                    format!("{shown} nests folders more than {MAX_SKILL_DEPTH} deep"),
                ));
            }
            let SkillBlob::Regular { data, executable } = blob else {
                notes.push(format!(
                    "{shown} is a committed symlink and isn't mirrored."
                ));
                continue;
            };
            if super::secret::is_secret_blob(&rel, data) {
                notes.push(format!(
                    "{shown} is a secret file, so it isn't mirrored (an earlier copy is removed; undo puts it back)."
                ));
                continue;
            }
            kept.push((
                path.clone(),
                data.clone(),
                Some(if *executable { 0o755 } else { 0o644 }),
            ));
        }
        skills.push(MirrorSkill {
            name: name.clone(),
            files: kept,
            held: Vec::new(),
            origin: skill_md::Origin::Own,
        });
    }
    let mut plan = plan_mirrors(root, mirrors, skills, graph, notes)?;
    plan_managed_lists(&names, &present, root, &mut plan, mirrors)?;
    Ok(plan)
}

/// A skill file's bytes and mode. `real` is its path from the project's
/// real root, below the source folder resolved once: every folder on the
/// way is opened by handle and the file with NOFOLLOW, so a link swapped
/// into the source while install plans, even to a file in the project (a
/// `.env`), is refused rather than read (reviews of d0a0f84 and c99eb3b).
/// No skill needs a link: the listing skips them. `shown` names it.
/// Its bytes, mode and how many names (hard links) it has.
pub(crate) fn read_source(
    root: &Path,
    real: &Path,
    shown: &Path,
) -> Result<(Vec<u8>, Option<u32>, u64), RunError> {
    #[cfg(any(test, feature = "__test-points"))]
    super::test_points::fire("source");
    let cant = |e| file_error(CODE_READ, root, shown, "read", e);
    let at = at::Landing {
        folder: real.parent().unwrap_or(Path::new("")).to_path_buf(),
        name: real.file_name().unwrap_or_default().to_os_string(),
        linked: false,
    };
    tree(root)?
        .read_linked(&at)
        .map_err(cant)?
        .ok_or_else(|| cant(std::io::ErrorKind::NotFound.into()))
}

/// A skill file as read: its path below the skill, bytes and mode.
pub(crate) type SourceFile = (PathBuf, Vec<u8>, Option<u32>);

/// How many folders deep a skill may go.
pub(crate) const MAX_SKILL_DEPTH: usize = 64;

/// The skills source's real path from the project's real root: `None`
/// when `.mdkg/skills` is a link, isn't there, or isn't in the project.
pub(crate) fn source_root(root: &Path) -> Option<PathBuf> {
    let source = root.join(".mdkg").join("skills");
    if fs::symlink_metadata(&source).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let canon = fs::canonicalize(root).ok()?;
    let real = fs::canonicalize(&source).ok()?;
    real.strip_prefix(&canon)
        .ok()
        .filter(|r| !r.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

/// The skills in the source folder, by handle: folders (never links)
/// holding a regular SKILL.md, each name as shown and as on disk. A `.git`
/// (a source that's a repository) isn't one; a folder install may not read
/// isn't either, and a SKILL.md that's a link makes no skill: both with a
/// note (review of 13b3e6e). Any other error reading a folder (out of
/// descriptors, a disk error) refuses install (review of 2d679cd). Each
/// folder is closed once looked at.
pub(crate) fn source_names(
    base: &at::Folder,
    notes: &mut Vec<String>,
) -> std::io::Result<Vec<(String, std::ffi::OsString)>> {
    let mut names = Vec::new();
    for (name, kind) in at::entries(base)? {
        if kind != at::Kind::Dir || name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let shown = format!(
            ".mdkg/skills/{}",
            crate::digest::clean(&name.to_string_lossy())
        );
        let entries = match at::child(base, &name).and_then(|f| at::entries(&f)) {
            Ok(l) => l,
            Err(e) if not_permitted(&e) => {
                notes.push(format!(
                    "{shown} can't be read ({e}), so it isn't mirrored as a skill."
                ));
                continue;
            }
            Err(e) => return Err(e),
        };
        match entries
            .iter()
            .find(|(n, _)| n == "SKILL.md")
            .map(|(_, k)| *k)
        {
            Some(at::Kind::File) => names.push((name.to_string_lossy().into_owned(), name)),
            Some(at::Kind::Link) => notes.push(format!(
                "{shown}/SKILL.md is reached through a link, so it isn't mirrored: install \
                 mirrors only skills whose files are in the project; copy it in to mirror it."
            )),
            _ => {}
        }
    }
    Ok(names)
}

/// Whether reading failed only because install isn't allowed to (EACCES,
/// EPERM): a folder like that is the user's to keep private.
pub(crate) fn not_permitted(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied
}

/// Every regular file under the source folder `folder`, relative to it
/// and sorted, by handle: each folder opened once from its parent, no link
/// listed or followed, nothing in a `.git` (a skill that's a clone: its git
/// files aren't the skill's), and no more than [`MAX_SKILL_DEPTH`] folders
/// deep (review of 13b3e6e).
pub(crate) fn source_files(
    folder: &at::Folder,
    below: &Path,
    depth: usize,
) -> std::io::Result<Vec<PathBuf>> {
    if depth > MAX_SKILL_DEPTH {
        return Err(std::io::Error::other(format!(
            "it nests folders more than {MAX_SKILL_DEPTH} deep"
        )));
    }
    let mut out = Vec::new();
    for (name, kind) in at::entries(folder)? {
        if name.eq_ignore_ascii_case(".git") {
            continue;
        }
        match kind {
            at::Kind::Dir => {
                let sub = at::child(folder, &name)?;
                out.extend(source_files(&sub, &below.join(&name), depth + 1)?);
            }
            at::Kind::File => out.push(below.join(&name)),
            _ => {}
        }
    }
    out.sort();
    Ok(out)
}

/// Each skill in `.mdkg/skills` (a folder with a SKILL.md), and whether
/// it's reached through a link. Such a skill isn't mirrored: its files
/// could come from outside the project. The whole
/// source counts as linked unless it really is in the project (a linked
/// `.mdkg` too, review of d0a0f84).
pub(crate) fn source_skills(root: &Path) -> Vec<(String, bool)> {
    let source = root.join(".mdkg").join("skills");
    let all_linked = !matches!(
        (fs::canonicalize(&source), fs::canonicalize(root)),
        (Ok(s), Ok(r)) if s.starts_with(&r) && s != r
    ) || fs::symlink_metadata(&source).is_ok_and(|m| m.file_type().is_symlink());
    fs::read_dir(&source)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("SKILL.md").is_file())
                .map(|e| {
                    let linked = all_linked || e.file_type().is_ok_and(|t| t.is_symlink());
                    (e.file_name().to_string_lossy().into_owned(), linked)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The first link on the way to `path` in a skill mirror, the path itself
/// included: install never follows one there, so a mirror folder linked
/// elsewhere can't make it write or delete there. The
/// one link allowed is a mirror root linked to the other mirror root, a
/// real folder (`.claude/skills -> ../.agents/skills`, or the reverse).
pub(crate) fn mirror_link(root: &Path, path: &Path) -> Option<PathBuf> {
    let parts: Vec<std::ffi::OsString> = path
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let m = at::mirror_of(&parts)?;
    let mut at = root.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        at.push(part);
        let linked = fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink());
        if linked && !(i == 1 && joined_mirrors(root, &at, m)) {
            return Some(at);
        }
    }
    None
}

/// Whether the link `link`, mirror `m`'s root, leads to the other mirror's
/// root, which is a real folder with no link on its way.
pub(crate) fn joined_mirrors(root: &Path, link: &Path, m: usize) -> bool {
    let [top, sub] = at::MIRRORS[1 - m];
    let other = root.join(top).join(sub);
    let real = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    real(&root.join(top))
        && real(&other)
        && matches!(
            (fs::canonicalize(link), fs::canonicalize(&other)),
            (Ok(a), Ok(b)) if a == b
        )
}

pub fn refuse_mirror_link(root: &Path, path: &Path) -> Result<(), RunError> {
    let Some(link) = mirror_link(root, path) else {
        return Ok(());
    };
    let why = if link == path {
        "is a link, and install never follows a link in a skill mirror".to_string()
    } else {
        format!(
            "is under the link {}, and install never follows a link in a skill mirror",
            crate::digest::clean(&rel(root, &link))
        )
    };
    Err(unmergeable(root, path, &why).with_hint(format!(
        "replace the link {} with a folder (only .claude/skills may link to .agents/skills, or \
         the reverse), then run install again",
        crate::digest::clean(&rel(root, &link))
    )))
}

/// Each skill mirror's list of the skills mdkg manages there (0.6.0's
/// name and format).
pub const MANAGED_LIST: &str = ".mdkg-managed.json";

/// `mdkg skills sync`: only the skill mirrors, planned, checked, applied
/// and recorded for `install --undo` exactly as install does them; where
/// the git folder refuses writes (an agent's sandbox), applied unrecorded,
/// with a note, and only over files sync wrote ([`execute_unrecorded`]).
pub fn sync_skills(
    root: &Path,
    dry_run: bool,
    undo_dir: Option<&Path>,
) -> Result<InstallReport, RunError> {
    let mut notes = Vec::new();
    // The mirrors are the worktree's own generated files: a sandbox that
    // writes the worktree but not the git folder, where the undo record
    // is, still refreshes them, unrecorded. Install itself, and its undo,
    // keep refusing without the record.
    let lock = match (dry_run, undo_dir) {
        (true, Some(dir)) => check_undo_lock_writable(dir).map(|()| None),
        _ => open_undo_lock(undo_dir, dry_run),
    };
    let (_held, unrecorded) = match lock {
        Ok(held) => (held, None),
        Err(e) if write_refused(&e) => {
            notes.push(format!(
                "install's undo record can't be written here ({e}), so this sync isn't \
                 recorded: `install --undo` counts the mirror files it changed as changed \
                 since install"
            ));
            (None, undo_dir)
        }
        Err(e) => return Err(undo_lock_failed(e)),
    };
    let mirrors = Projections::read(root)?.mirrors();
    let mut source = skills_source(root)?;
    let plan = if let Some(committed) = &source.committed {
        notes.push(format!(
            "projected {}: this linked worktree isn't on {}",
            committed.describe(),
            committed.branch
        ));
        plan_committed_skills(committed, root, &mirrors, &mut source.graph, &mut notes)?
    } else {
        let from = &source.dir;
        let mut plan = skills(
            from,
            root,
            &mut notes,
            &mirrors,
            &mut source.graph,
            skill_md::Origin::Own,
        )?;
        managed_lists(from, root, &mut plan, &mirrors)?;
        let mut linked = linked_skill_notes(from);
        linked.append(&mut notes);
        notes = linked;
        plan
    };
    match unrecorded {
        None => execute(root, &plan, dry_run, undo_dir)?,
        Some(record) => execute_unrecorded(root, &plan, dry_run, record)?,
    }
    let changes = plan
        .iter()
        .filter(|p| p.action != Action::Unchanged)
        .map(|p| Change {
            path: rel(root, &p.path),
            action: p.action,
        })
        .collect();
    Ok(InstallReport { changes, notes })
}

/// What unrecorded syncs wrote in one worktree: each file's contents by
/// hash, kept in this user's private folder ([`private_skills_state`]).
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Unrecorded {
    pub(crate) root: String,
    pub(crate) files: std::collections::BTreeMap<String, Vec<String>>,
}

impl Unrecorded {
    /// Whether an unrecorded sync wrote `hash` at `path`.
    pub(crate) fn holds(&self, path: &str, hash: &Option<String>) -> bool {
        hash.as_ref()
            .is_some_and(|h| self.files.get(path).is_some_and(|known| known.contains(h)))
    }
}

/// Where unrecorded syncs of the project at `canon` (its canonical root)
/// keep what they wrote, in this user's private folder, made when `create`.
pub(crate) fn unrecorded_journal(canon: &str, create: bool) -> std::io::Result<PathBuf> {
    private_skills_state(create).map(|d| {
        d.join("unrecorded")
            .join(format!("{}.json", sha256(canon.as_bytes())))
    })
}

/// The journal at `path`; an unreadable or foreign one vouches for
/// nothing.
pub(crate) fn load_unrecorded(path: &Path, canon: &str) -> Unrecorded {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|u: &Unrecorded| u.root == canon)
        .unwrap_or_else(|| Unrecorded {
            root: canon.to_string(),
            files: Default::default(),
        })
}

/// Applies a sync plan where install's undo record (at `record`) can't be
/// written, without losing anything undo couldn't give back: it replaces or
/// removes only files sync wrote, that is install's output as the record
/// (still readable) has it, or what an earlier unrecorded sync wrote. Any
/// other file there, such as one the user added in a mirrored skill's
/// folder or an edit to a mirror, refuses the whole sync, which changes
/// nothing.
pub(crate) fn execute_unrecorded(
    root: &Path,
    plan: &[Planned],
    dry_run: bool,
    record: &Path,
) -> Result<(), RunError> {
    let manifest = load_manifest(root, record)?;
    let canon = canonical_root(root)?;
    let journal = match unrecorded_journal(&canon, !dry_run) {
        Ok(path) => Some(path),
        Err(e) if dry_run && e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(RunError::io("can't open this user's temporary folder", e)),
    };
    let mut known = journal
        .as_ref()
        .map(|path| load_unrecorded(path, &canon))
        .unwrap_or_default();
    let changes: Vec<&Planned> = plan
        .iter()
        .filter(|p| matches!(p.op, Op::Write(..) | Op::Remove))
        .collect();
    for p in &changes {
        let Some((bytes, _)) = read_at(root, &p.path, &p.at)? else {
            continue;
        };
        let now = Some(sha256(&bytes));
        if hash_of(&p.op) == now {
            continue;
        }
        let path = rel(root, &p.path);
        let recorded = manifest.as_ref().is_some_and(|m| {
            m.records
                .iter()
                .any(|r| r.path == path && r.by_install_content(&now))
        });
        if !recorded && !known.holds(&path, &now) {
            let mut e = RunError::failure(
                CODE_CONFLICT,
                format!(
                    "{path} isn't a file sync wrote, and install's undo record can't be \
                     written here to keep it, so nothing was synced"
                ),
            )
            .with_hint(
                "run skills sync where the repository's git folder is writable, which \
                 records the file for `install --undo`, or move the file out of the mirror",
            );
            e.path = Some(path);
            return Err(e);
        }
    }
    let Some(journal) = journal.filter(|_| !dry_run) else {
        return execute(root, plan, true, None);
    };
    let save = |u: &Unrecorded| -> Result<(), RunError> {
        let fail = |e: std::io::Error| RunError::io("can't save what this sync wrote", e);
        let dir = journal.parent().unwrap_or(&journal);
        fs::create_dir_all(dir).map_err(fail)?;
        let part = journal.with_extension(format!("{}.part", std::process::id()));
        let bytes = serde_json::to_vec(u).map_err(|e| fail(std::io::Error::other(e)))?;
        fs::write(&part, bytes).map_err(fail)?;
        fs::rename(&part, &journal).map_err(fail)
    };
    // What each file will hold is saved first, so a sync that stops
    // halfway still vouches for what it wrote.
    for p in &changes {
        if let Some(h) = hash_of(&p.op) {
            let hashes = known.files.entry(rel(root, &p.path)).or_default();
            if !hashes.contains(&h) {
                hashes.push(h);
            }
        }
    }
    save(&known)?;
    execute(root, plan, false, None)?;
    for p in &changes {
        let path = rel(root, &p.path);
        match hash_of(&p.op) {
            Some(h) => {
                known.files.insert(path, vec![h]);
            }
            None => {
                known.files.remove(&path);
            }
        }
    }
    save(&known)
}

/// Whether a write failed because the folder refuses writes (permission,
/// a sandbox's policy, a read-only file system), not for a fault of the
/// file itself.
pub(crate) fn write_refused(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

/// What install would do to the skill mirrors, planned exactly as install
/// plans them (the same `skills` and managed-list planners) and filtered by
/// the setup's `keep` rule, with nothing written: `skills validate`'s
/// verdict in ref mode. `changes` are the mirror files
/// install would create, update or remove; `left_alone` the planned ones
/// `keep` leaves (the professional setup's tracked or linked files).
pub fn preview_skill_mirrors(
    source: &Path,
    root: &Path,
    projections: &Projections,
    keep: &dyn Fn(&Path) -> bool,
) -> Result<SkillPreview, RunError> {
    let mut graph = skill_md::Graph::at(source);
    preview_skill_mirrors_with_graph(source, root, projections, keep, &mut graph)
}

/// [`preview_skill_mirrors`] filling `<!-- mdkg:include ... -->` from `graph`
/// (e.g. a committed graph tip in read-only `doctor` runs).
pub fn preview_skill_mirrors_with_graph(
    source: &Path,
    root: &Path,
    projections: &Projections,
    keep: &dyn Fn(&Path) -> bool,
    graph: &mut skill_md::Graph,
) -> Result<SkillPreview, RunError> {
    let mut notes = Vec::new();
    let mirrors = projections.mirrors();
    let mut plan = skills(
        source,
        root,
        &mut notes,
        &mirrors,
        graph,
        skill_md::Origin::Own,
    )?;
    managed_lists(source, root, &mut plan, &mirrors)?;
    let mut left_alone = Vec::new();
    plan.retain(|p| {
        let kept = keep(&p.path);
        if !kept && p.action != Action::Unchanged {
            left_alone.push(rel(root, &p.path));
        }
        kept
    });
    Ok(SkillPreview {
        changes: plan
            .iter()
            .filter(|p| p.action != Action::Unchanged)
            .map(|p| Change {
                path: rel(root, &p.path),
                action: p.action,
            })
            .collect(),
        left_alone,
        notes,
        mirrors: mirrors
            .iter()
            .map(|m| m.trim_end_matches('/').to_owned())
            .collect(),
    })
}

/// [`preview_skill_mirrors`]'s answer.
#[derive(Debug, Clone, Default)]
pub struct SkillPreview {
    pub changes: Vec<Change>,
    pub left_alone: Vec<String>,
    /// The planner's notes, such as the source files it skips.
    pub notes: Vec<String>,
    /// The mirror folders planned, relative to the root.
    pub mirrors: Vec<String>,
}

/// Plans each mirror's list of the skills mdkg keeps there, as 0.6.0
/// writes it (`validate` expects it, and it marks which folders are
/// mdkg's), and the removal of skills the list had whose source is gone.
pub fn managed_lists(
    source: &Path,
    root: &Path,
    plan: &mut Vec<Planned>,
    mirrors: &[&str],
) -> Result<(), RunError> {
    // Read again, failing on any error: a skill this scan missed would be
    // taken for retired and its mirror removed.
    let present: BTreeSet<_> = present_skills(source)?.into_iter().collect();
    let mut names: Vec<String> = source_skills(source)
        .into_iter()
        .filter(|(name, linked)| !linked && present.contains(name))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    plan_managed_lists(&names, &present, root, plan, mirrors)
}

fn plan_managed_lists(
    names: &[String],
    present: &BTreeSet<String>,
    root: &Path,
    plan: &mut Vec<Planned>,
    mirrors: &[&str],
) -> Result<(), RunError> {
    for mirror in mirrors {
        let path = root.join(mirror).join(MANAGED_LIST);
        refuse_mirror_link(root, &path)?;
        let (old, at) = read_text(root, &path)?;
        if names.is_empty() && old.is_none() {
            continue;
        }
        // A skill the list had whose source is gone is retired: its
        // mirrored files go, through the same checks and undo record. One
        // whose folder keeps something sync doesn't remove (a link) stays
        // on the list, so `skills validate` still reports it.
        let mut managed = names.to_vec();
        for slug in old.as_deref().map(managed_slugs).unwrap_or_default() {
            if names.contains(&slug) {
                continue;
            }
            // Still in the source but not mirrored (reached through a
            // link): it stays on the list, and its mirror stays.
            if present.contains(&slug) {
                managed.push(slug);
                continue;
            }
            let to = root.join(mirror).join(&slug);
            refuse_mirror_link(root, &to)?;
            if !fs::symlink_metadata(&to).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            for f in files_under(&to, false) {
                let path = to.join(&f);
                plan.push(Planned {
                    at: locate(root, &path, false)?,
                    path,
                    action: Action::Removed,
                    op: Op::Remove,
                });
            }
            if unplanned_entry(&to).is_some() {
                managed.push(slug);
            }
        }
        managed.sort();
        let text = pretty(&json!({ "managed_slugs": managed }));
        plan.push(plan_text(path, at, old.as_deref(), text));
    }
    Ok(())
}

/// Every skill in `.mdkg/skills/` (a folder, or a link to one, holding a
/// SKILL.md), never missing one: no folder at all is none, a listing that
/// fails (or a link to it that leads nowhere) is an error, and an entry
/// that is a link, or whose SKILL.md is one or can't be checked, counts as
/// there (install skips it with a note; it isn't retired). Links are never
/// followed: one that leads nowhere for now is still a skill.
pub(crate) fn present_skills(root: &Path) -> Result<Vec<String>, RunError> {
    let source = root.join(".mdkg").join("skills");
    let cant = |e| file_error(CODE_READ, root, &source, "list", e);
    let entries = match fs::read_dir(&source) {
        Ok(e) => e,
        // Nothing there at all, not even a link.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(&source).is_err() =>
        {
            return Ok(Vec::new());
        }
        Err(e) => return Err(cant(e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(cant)?;
        if entry.file_type().is_ok_and(|t| t.is_symlink()) {
            names.push(entry.file_name().to_string_lossy().into_owned());
            continue;
        }
        let file = entry.path().join("SKILL.md");
        match fs::symlink_metadata(&file) {
            Ok(_) => names.push(entry.file_name().to_string_lossy().into_owned()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(_) => names.push(entry.file_name().to_string_lossy().into_owned()),
        }
    }
    names.sort();
    Ok(names)
}

/// The skill names a mirror's managed list holds: each one a single plain
/// folder name, so a list someone edited can't name a path elsewhere.
pub fn managed_slugs(text: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    v.get("managed_slugs")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| {
                    let mut parts = Path::new(s).components();
                    matches!(parts.next(), Some(std::path::Component::Normal(_)))
                        && parts.next().is_none()
                        && !s.contains(['/', '\\'])
                })
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// A note for each skill reached through a link, which isn't mirrored.
pub fn linked_skill_notes(root: &Path) -> Vec<String> {
    let mut linked: Vec<String> = source_skills(root)
        .into_iter()
        .filter(|(_, linked)| *linked)
        .map(|(name, _)| crate::digest::clean(&name))
        .collect();
    linked.sort();
    linked
        .into_iter()
        .map(|name| {
            format!(
                ".mdkg/skills/{name} is reached through a link, so it isn't mirrored: install \
                 mirrors only skills whose files are in the project; copy it in to mirror it."
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::test_points::{mode, root, skill};
    use crate::projection;

    /// `git` in `r`, with no user or system config and no hooks.
    #[cfg(unix)]
    fn git_in(r: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(r)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", r)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fileMode=true",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("utf8")
    }

    /// SKILLSYNCMODE: a sync writes an executable script into a fresh
    /// mirror as 0755, a sync over matching mirrors leaves `git status`
    /// clean, and a sync over mirror copies that lost their exec bit
    /// (0644, as an earlier build wrote them) puts it back, clean again.
    #[cfg(unix)]
    #[test]
    fn a_skills_sync_keeps_script_modes_and_leaves_git_status_clean() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("syncmode");
        crate::test_git::init(&r, "main");
        let scripts = r.join(".mdkg/skills/build/scripts");
        fs::create_dir_all(&scripts).expect("d");
        fs::write(
            r.join(".mdkg/skills/build/SKILL.md"),
            "---\nname: build\n---\n",
        )
        .expect("w");
        fs::write(scripts.join("check.sh"), "echo\n").expect("w");
        fs::set_permissions(scripts.join("check.sh"), fs::Permissions::from_mode(0o755))
            .expect("chmod");
        fs::write(scripts.join("notes.md"), "notes\n").expect("w");
        fs::set_permissions(scripts.join("notes.md"), fs::Permissions::from_mode(0o644))
            .expect("chmod");
        let modes = |r: &Path| {
            [".claude", ".agents"].map(|m| {
                let at = |f: &str| mode(&r.join(m).join("skills/build/scripts").join(f));
                (at("check.sh"), at("notes.md"))
            })
        };
        let want = [(Some(0o755), Some(0o644)); 2];
        // A fresh mirror.
        sync_skills(&r, false, None).expect("sync");
        assert_eq!(modes(&r), want);
        git_in(&r, &["add", "-A"]);
        git_in(&r, &["commit", "-q", "-m", "mirrors"]);
        let staged = git_in(&r, &["ls-files", "-s", ".claude/skills", ".agents/skills"]);
        assert_eq!(staged.matches("100755 ").count(), 2, "{staged}");
        // Over matching mirrors: nothing changes.
        let again = sync_skills(&r, false, None).expect("again");
        assert!(
            again.changes.iter().all(|c| c.action == Action::Unchanged),
            "{:?}",
            again.changes
        );
        assert_eq!(git_in(&r, &["status", "--porcelain"]), "");
        // Over mirror copies that lost their exec bit.
        for m in [".claude", ".agents"] {
            let copy = r.join(m).join("skills/build/scripts/check.sh");
            fs::set_permissions(&copy, fs::Permissions::from_mode(0o644)).expect("chmod");
        }
        assert_ne!(git_in(&r, &["status", "--porcelain"]), "");
        let repaired = sync_skills(&r, false, None).expect("repair");
        let updated: Vec<&str> = repaired
            .changes
            .iter()
            .filter(|c| c.action == Action::Updated)
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(updated.len(), 2, "{:?}", repaired.changes);
        assert_eq!(modes(&r), want);
        assert_eq!(git_in(&r, &["status", "--porcelain"]), "");
        let _ = fs::remove_dir_all(r);
    }

    #[test]
    fn a_source_that_cant_be_read_retires_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let r = root("retire-unread");
        skill(&r, &[]);
        sync_skills(&r, false, None).expect("sync");
        assert!(r.join(".claude/skills/s/SKILL.md").is_file());
        // The skill's folder can't be read now: it isn't taken for gone.
        let folder = r.join(".mdkg/skills/s");
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).expect("chmod");
        let present = present_skills(&r);
        let mut plan = Vec::new();
        let listed = managed_lists(&r, &r, &mut plan, &projection::MIRRORS);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(present.expect("present"), ["s"]);
        listed.expect("lists");
        assert!(
            !plan.iter().any(|p| matches!(p.op, Op::Remove)),
            "{:?}",
            plan.iter().map(|p| &p.path).collect::<Vec<_>>()
        );
        // A listing that fails is an error, never "no skills".
        fs::set_permissions(r.join(".mdkg/skills"), fs::Permissions::from_mode(0o000))
            .expect("chmod");
        let failed = present_skills(&r);
        // Root reads anything, so only a run that can't proves this half.
        let root_reads = fs::read_dir(r.join(".mdkg/skills")).is_ok();
        fs::set_permissions(r.join(".mdkg/skills"), fs::Permissions::from_mode(0o755))
            .expect("chmod");
        if !root_reads {
            assert!(failed.is_err());
        }
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn a_source_link_that_leads_nowhere_retires_nothing() {
        let r = root("retire-dangling");
        skill(&r, &[]);
        sync_skills(&r, false, None).expect("sync");
        let src = r.join(".mdkg/skills/s");
        let away = r.join("away");
        // The skill's folder, then its SKILL.md, become links to nothing.
        fs::rename(&src, &away).expect("mv");
        std::os::unix::fs::symlink(r.join("gone"), &src).expect("ln");
        assert_eq!(present_skills(&r).expect("present"), ["s"]);
        fs::remove_file(&src).expect("rm");
        fs::create_dir_all(&src).expect("mkdir");
        std::os::unix::fs::symlink(r.join("gone"), src.join("SKILL.md")).expect("ln");
        assert_eq!(present_skills(&r).expect("present"), ["s"]);
        let mut plan = Vec::new();
        managed_lists(&r, &r, &mut plan, &projection::MIRRORS).expect("lists");
        assert!(!plan.iter().any(|p| matches!(p.op, Op::Remove)));
        // The whole source folder is a link to nothing: an error.
        fs::remove_dir_all(r.join(".mdkg/skills")).expect("rm");
        std::os::unix::fs::symlink(r.join("gone"), r.join(".mdkg/skills")).expect("ln");
        assert!(present_skills(&r).is_err());
        assert!(sync_skills(&r, false, None).is_err());
        assert!(r.join(".claude/skills/s/SKILL.md").is_file());
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn a_retired_skill_leaves_its_mirrors_and_the_list() {
        let r = root("retire");
        skill(&r, &[("a.md", "a")]);
        sync_skills(&r, false, None).expect("sync");
        fs::remove_dir_all(r.join(".mdkg/skills/s")).expect("rm");
        let report = sync_skills(&r, false, None).expect("sync");
        assert!(!r.join(".claude/skills/s").exists(), "{report:?}");
        assert!(!r.join(".agents/skills/s").exists());
        let list = fs::read_to_string(r.join(".claude/skills").join(MANAGED_LIST)).expect("list");
        assert_eq!(managed_slugs(&list), Vec::<String>::new());
        // A hand-edited list can't reach outside its mirror.
        fs::write(
            r.join(".claude/skills").join(MANAGED_LIST),
            r#"{"managed_slugs": ["../../.mdkg", "..", "a/b", "/etc"]}"#,
        )
        .expect("w");
        sync_skills(&r, false, None).expect("sync");
        assert!(r.join(".mdkg").exists());
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn only_a_permission_error_makes_a_skill_folder_a_note() {
        // Review of 2d679cd: running out of descriptors was a note, and
        // install said ok with skills missing.
        assert!(not_permitted(&std::io::ErrorKind::PermissionDenied.into()));
        for code in [rustix::io::Errno::MFILE, rustix::io::Errno::IO] {
            let e = std::io::Error::from_raw_os_error(code.raw_os_error());
            assert!(!not_permitted(&e), "{e}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_file_is_never_read_through_a_link_outside_the_project() {
        let r = root("sourcelink");
        let outside = root("sourcelink-outside");
        fs::write(outside.join("id"), "secret").expect("w");
        fs::create_dir_all(r.join(".mdkg/skills")).expect("d");
        std::os::unix::fs::symlink(&outside, r.join(".mdkg/skills/s")).expect("ln");
        let shown = r.join(".mdkg/skills/s/id");
        assert!(read_source(&r, Path::new(".mdkg/skills/s/id"), &shown).is_err());
        let _ = fs::remove_dir_all(r);
        let _ = fs::remove_dir_all(outside);
    }
}
