//! The lines install adds to the checkout's `.gitignore`
//! ([`ignore_files`]) and to the clone's `info/exclude`
//! ([`exclude_lines`]), recorded beside the undo record so `install
//! --undo` takes out just them.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::apply::{execute, lock_undo};
use super::record::{STALE, canonical_root, refuse_stale, stamp_checkout};
use super::{
    Action, CODE_READ, Op, Planned, file_error, locate, plan_text, read_text, unmergeable,
    write_atomically,
};
use crate::error::RunError;

/// Whether the exclude `file` holds `line` now.
pub fn excludes(file: &Path, line: &str) -> bool {
    fs::read_to_string(file).is_ok_and(|t| t.lines().any(|l| l.trim_end_matches('\r') == line))
}

/// G24: `/<target>` for each of `targets` that `root`'s own `.gitignore`
/// doesn't hold (as that line or as the bare target), written as install
/// writes any file, checked first. Install owns the lines it adds, not
/// the file (dec-01a18ee0 item 12): they're recorded in `undo_dir`'s
/// [`IGNORE_RECORD`], so `install --undo` takes out just them, whatever
/// else was edited since. The targets it added.
pub fn ignore_files(
    root: &Path,
    targets: &[&str],
    undo_dir: Option<&Path>,
) -> Result<Vec<String>, RunError> {
    let _held = lock_undo(undo_dir)?;
    let path = root.join(".gitignore");
    let (old, at) = read_text(root, &path)?;
    let mut text = old.clone().unwrap_or_default();
    let held: Vec<String> = text
        .lines()
        .map(|l| l.trim_end_matches('\r').to_owned())
        .collect();
    let added: Vec<String> = targets
        .iter()
        .filter(|t| !held.iter().any(|l| l == *t || *l == format!("/{t}")))
        .map(|t| (*t).to_owned())
        .collect();
    if added.is_empty() {
        return Ok(added);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for t in &added {
        text.push_str(&format!("/{t}\n"));
    }
    // Recorded first: a write that then fails leaves lines undo won't
    // find, which it skips.
    if let Some(dir) = undo_dir {
        let mut record = load_ignore_record(root, dir)?.unwrap_or_default();
        record.root = canonical_root(root)?;
        record.checkout = stamp_checkout(root)?;
        record.created |= old.is_none();
        for t in &added {
            let line = format!("/{t}");
            if !record.lines.contains(&line) {
                record.lines.push(line);
            }
        }
        let bytes = serde_json::to_vec_pretty(&record).unwrap_or_default();
        write_atomically(root, &dir.join(IGNORE_RECORD), &bytes)?;
    }
    execute(
        root,
        &[plan_text(path, at, old.as_deref(), text)],
        false,
        None,
    )?;
    Ok(added)
}

/// The `.gitignore` lines install added ([`ignore_files`]), in the undo
/// folder beside its manifest.
pub(crate) const IGNORE_RECORD: &str = "gitignore.json";

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct IgnoreRecord {
    /// The project root it's for (canonical), checked as the manifest's is.
    #[serde(default)]
    pub(crate) root: String,
    /// The checkout it's for ([`checkout_stamp`]).
    #[serde(default)]
    pub(crate) checkout: String,
    /// Whether install created `.gitignore`.
    pub(crate) created: bool,
    /// The lines it added, as written.
    pub(crate) lines: Vec<String>,
}

pub(crate) fn load_ignore_record(
    root: &Path,
    dir: &Path,
) -> Result<Option<IgnoreRecord>, RunError> {
    let path = dir.join(IGNORE_RECORD);
    let record: IgnoreRecord = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
            unmergeable(
                root,
                &path,
                "isn't install's record of its .gitignore lines",
            )
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(file_error(CODE_READ, root, &path, "read", e)),
    };
    if record.root != canonical_root(root)? {
        return Err(unmergeable(root, &path, "is the record of another project"));
    }
    refuse_stale(root, &path, &record.checkout)?;
    Ok(Some(record))
}

/// What undo does to `.gitignore`: take out each line install added that's
/// still there, and remove the file when install created it and nothing
/// else is left. `None` when none of its lines is there.
pub(crate) fn ignore_undo(root: &Path, record: &IgnoreRecord) -> Result<Option<Planned>, RunError> {
    let path = root.join(".gitignore");
    let (old, at) = read_text(root, &path)?;
    let Some(old) = old else {
        return Ok(None);
    };
    let mut left: Vec<&str> = old.split_inclusive('\n').collect();
    let mut taken = false;
    for line in &record.lines {
        if let Some(i) = left
            .iter()
            .position(|l| l.trim_end_matches(['\n', '\r']) == line)
        {
            left.remove(i);
            taken = true;
        }
    }
    if !taken {
        return Ok(None);
    }
    let text = left.concat();
    if record.created && text.trim().is_empty() {
        let at = locate(root, &path, false)?;
        return Ok(Some(Planned {
            path,
            action: Action::Removed,
            op: Op::Remove,
            at,
        }));
    }
    Ok(Some(plan_text(path, at, Some(&old), text)))
}

/// The common `info/exclude` lines install added ([`exclude_lines`]), in
/// the undo folder beside its manifest.
pub(crate) const EXCLUDE_RECORD: &str = "exclude.json";

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ExcludeRecord {
    /// The project root it's for (canonical), checked as the manifest's is.
    pub(crate) root: String,
    /// The checkout it's for ([`checkout_stamp`]).
    #[serde(default)]
    pub(crate) checkout: String,
    /// The exclude file the lines are in.
    pub(crate) file: String,
    /// The lines it added, as written.
    pub(crate) lines: Vec<String>,
    /// The lines it needed and found there already: never its to take
    /// out, but kept while it relies on them.
    #[serde(default)]
    pub(crate) relied: Vec<String>,
}

pub(crate) fn load_exclude_record(
    root: &Path,
    dir: &Path,
) -> Result<Option<ExcludeRecord>, RunError> {
    let path = dir.join(EXCLUDE_RECORD);
    let record: ExcludeRecord = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
            unmergeable(
                root,
                &path,
                "isn't install's record of its info/exclude lines",
            )
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(file_error(CODE_READ, root, &path, "read", e)),
    };
    if record.root != canonical_root(root)? {
        return Err(unmergeable(root, &path, "is the record of another project"));
    }
    refuse_stale(root, &path, &record.checkout)?;
    Ok(Some(record))
}

pub(crate) fn save_exclude_record(
    root: &Path,
    dir: &Path,
    record: &ExcludeRecord,
) -> Result<(), RunError> {
    let bytes = serde_json::to_vec_pretty(record).unwrap_or_default();
    write_atomically(root, &dir.join(EXCLUDE_RECORD), &bytes)
}

/// `file`'s text and its lines (without line ends); a missing file is
/// empty. It must be a plain file.
pub(crate) fn exclude_text(root: &Path, file: &Path) -> Result<String, RunError> {
    match fs::symlink_metadata(file) {
        Ok(m) if !m.is_file() => Err(unmergeable(root, file, "must be a plain file")),
        Ok(_) => fs::read_to_string(file).map_err(|e| file_error(CODE_READ, root, file, "read", e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(file_error(CODE_READ, root, file, "read", e)),
    }
}

/// The exclude line naming exactly the repository-relative `path`: rooted,
/// with the characters git would read as a pattern (`\\`, `*`, `?`, `[`,
/// and trailing spaces) escaped, so `report[1].md` names itself and not
/// `report1.md`. `None` for a name with a control character (a line break
/// would start another rule): it has no line (#13895).
pub fn exclude_pattern(path: &str) -> Option<String> {
    if path.is_empty() || path.chars().any(char::is_control) {
        return None;
    }
    let body = path.trim_end_matches(' ');
    let mut line = String::from("/");
    for c in body.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            line.push('\\');
        }
        line.push(c);
    }
    for _ in 0..path.len() - body.len() {
        line.push_str("\\ ");
    }
    Some(line)
}

/// The clone's common `info/exclude`, for the undo folder `dir`
/// (`<common>/mdkg/install/<id>`): the only file an exclude record may
/// name, whatever it says (#13895).
pub(crate) fn exclude_file_of(dir: &Path) -> Option<PathBuf> {
    let common = dir.parent()?.parent()?.parent()?;
    Some(common.join("info").join("exclude"))
}

/// Adds each of `lines` that `file` (the clone's common `info/exclude`)
/// doesn't hold. Install owns the lines it adds, not the file, as with
/// `.gitignore` (dec-01a18ee0 item 12): they're recorded in `undo_dir`'s
/// [`EXCLUDE_RECORD`] before the file is written, so `install --undo`
/// takes them out again, and so does [`unexclude_lines`] when the write
/// they were added for fails. The lines it added.
pub fn exclude_lines(
    root: &Path,
    file: &Path,
    lines: &[String],
    undo_dir: Option<&Path>,
) -> Result<Vec<String>, RunError> {
    let old = exclude_text(root, file)?;
    let held: Vec<&str> = old.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut added: Vec<String> = Vec::new();
    let mut found: Vec<String> = Vec::new();
    for l in lines {
        if held.contains(&l.as_str()) {
            found.push(l.clone());
        } else if !added.contains(l) {
            added.push(l.clone());
        }
    }
    if let Some(dir) = undo_dir {
        let mut record = load_exclude_record(root, dir)?.unwrap_or_default();
        let before = (record.lines.len(), record.relied.len());
        record.root = canonical_root(root)?;
        record.checkout = stamp_checkout(root)?;
        record.file = file.to_string_lossy().into_owned();
        for l in &added {
            if !record.lines.contains(l) {
                record.lines.push(l.clone());
            }
        }
        for l in found {
            if !record.lines.contains(&l) && !record.relied.contains(&l) {
                record.relied.push(l);
            }
        }
        if (record.lines.len(), record.relied.len()) != before {
            save_exclude_record(root, dir, &record)?;
        }
    }
    if added.is_empty() {
        return Ok(added);
    }
    let mut text = old;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for l in &added {
        text.push_str(l);
        text.push('\n');
    }
    if let Err(e) = write_atomically(root, file, text.as_bytes()) {
        // Not added after all: no record of owning them (#13895).
        if let Some(dir) = undo_dir
            && let Ok(Some(mut record)) = load_exclude_record(root, dir)
        {
            record.lines.retain(|l| !added.contains(l));
            let _ = save_exclude_record(root, dir, &record);
        }
        return Err(e);
    }
    Ok(added)
}

/// `text` without the first line equal to each of `lines`; `None` when it
/// holds none of them.
pub(crate) fn without_lines(text: &str, lines: &[String]) -> Option<String> {
    let mut left: Vec<&str> = text.split_inclusive('\n').collect();
    let mut taken = false;
    for line in lines {
        if let Some(i) = left
            .iter()
            .position(|l| l.trim_end_matches(['\n', '\r']) == line)
        {
            left.remove(i);
            taken = true;
        }
    }
    taken.then(|| left.concat())
}

/// Takes `lines`, which [`exclude_lines`] just added, back out of `file`
/// and the record: the write they were added for didn't happen.
pub fn unexclude_lines(
    root: &Path,
    file: &Path,
    lines: &[String],
    undo_dir: Option<&Path>,
) -> Result<(), RunError> {
    if lines.is_empty() {
        return Ok(());
    }
    if let Some(text) = without_lines(&exclude_text(root, file)?, lines) {
        write_atomically(root, file, text.as_bytes())?;
    }
    if let Some(dir) = undo_dir
        && let Some(mut record) = load_exclude_record(root, dir)?
    {
        record.lines.retain(|l| !lines.contains(l));
        save_exclude_record(root, dir, &record)?;
    }
    Ok(())
}

/// Another checkout's exclude record, with a line handed to it.
pub(crate) type Handed = (PathBuf, ExcludeRecord);

/// What undo does to the exclude file: each line install added that's
/// still there taken out, except one another checkout's install added or
/// relies on (the file is the clone's, and its lines match in every
/// worktree). A line another one relies on becomes that one's, so the
/// last undo takes it out. The file's new text (`None` when nothing's
/// taken out) and the other records to save.
pub(crate) fn exclude_undo(
    root: &Path,
    dir: &Path,
    record: &ExcludeRecord,
) -> Result<(Option<String>, Vec<Handed>), RunError> {
    // Only the clone's own exclude file, whatever the record names.
    let file = exclude_file_of(dir)
        .filter(|f| Path::new(&record.file) == f.as_path())
        .ok_or_else(|| {
            unmergeable(
                root,
                &dir.join(EXCLUDE_RECORD),
                "names a file other than this clone's info/exclude",
            )
        })?;
    // Another checkout's record that can't be read may rely on any line:
    // then every line stays (#13895).
    let mut unreadable = false;
    let mut others: Vec<(PathBuf, ExcludeRecord)> = Vec::new();
    match dir.parent().map(fs::read_dir) {
        Some(Ok(entries)) => {
            for entry in entries {
                let Ok(entry) = entry else {
                    unreadable = true;
                    continue;
                };
                let p = entry.path();
                // The folder's own name, not the path: a clone under
                // `app.stale-branch/` isn't set aside (#13961).
                if p == dir || entry.file_name().to_string_lossy().contains(STALE) {
                    continue;
                }
                match fs::read(p.join(EXCLUDE_RECORD)) {
                    Ok(b) => match serde_json::from_slice::<ExcludeRecord>(&b) {
                        Ok(r) if r.file == record.file => others.push((p, r)),
                        Ok(_) => {}
                        Err(_) => unreadable = true,
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {}
                    Err(_) => unreadable = true,
                }
            }
        }
        _ => unreadable = true,
    }
    if unreadable {
        return Ok((None, Vec::new()));
    }
    let mut mine = Vec::new();
    let mut handed = Vec::new();
    for l in &record.lines {
        if others.iter().any(|(_, r)| r.lines.contains(l)) {
            continue;
        }
        match others.iter_mut().find(|(_, r)| r.relied.contains(l)) {
            Some((d, r)) => {
                r.relied.retain(|x| x != l);
                r.lines.push(l.clone());
                handed.push(d.clone());
            }
            None => mine.push(l.clone()),
        }
    }
    others.retain(|(d, _)| handed.contains(d));
    let text = without_lines(&exclude_text(root, &file)?, &mine);
    Ok((text, others))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclude_lines_name_exactly_their_path() {
        // #13895: pattern characters are escaped; a line break has no line.
        assert_eq!(exclude_pattern(".mcp.json").as_deref(), Some("/.mcp.json"));
        assert_eq!(
            exclude_pattern("skills/report[1]*?.md").as_deref(),
            Some("/skills/report\\[1]\\*\\?.md")
        );
        assert_eq!(exclude_pattern("a\\b").as_deref(), Some("/a\\\\b"));
        assert_eq!(exclude_pattern("x  ").as_deref(), Some("/x\\ \\ "));
        assert_eq!(exclude_pattern("note\n*.rs"), None);
        assert_eq!(exclude_pattern("a\rb"), None);
    }
}
