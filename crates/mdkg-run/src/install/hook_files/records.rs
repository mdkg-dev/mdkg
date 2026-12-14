//! The two paths can differ. Git resolves the effective path (including
//! global settings and tilde expansion), but undo needs the raw local value.

use std::path::Path;

use mdkg_session::error::RunError;
use mdkg_session::install::at::{Folder, Links, Tree};
use mdkg_session::install::{git_config_at, local_config};

use super::{
    GIT_INSTALLED_FROM, GIT_PREVIOUS, GIT_PREVIOUS_LOCAL, git_failed, git_hooks_dir,
    read_capped_file,
};

pub(super) const EMPTY_PATH: &str = "core.hooksPath is empty";
const SET_PATH: &str = "Unset it or set it to a hooks directory before installing hooks:git";
pub(super) const RESTORE: &str = "Restore the missing records from backup or manually restore the original \
    local core.hooksPath (unset it if originally unset) before retrying";

pub(super) fn refusal(problem: String) -> RunError {
    git_failed(problem).with_hint(RESTORE)
}

fn missing(name: &str) -> String {
    format!("hooks:git record {name} is missing, unreadable or invalid")
}

pub(super) fn folder(common: &Path) -> Result<Folder, String> {
    let dir = git_hooks_dir(common);
    let rel = dir.strip_prefix(common).unwrap_or(&dir);
    Tree::open(common)
        .and_then(|tree| tree.folder(rel, false, Links::Never))
        .map_err(|_| format!(
            "the managed hooks:git folder {} is missing or unreadable. Neither {GIT_PREVIOUS} nor \
             {GIT_PREVIOUS_LOCAL} can be read. All worktrees share the repository's core.hooksPath. \
             Without {GIT_INSTALLED_FROM}, mdkg cannot identify the installing worktree, so Git hook sync \
             and undo stop in every worktree while core.hooksPath points here",
            dir.display()
        ))
}

pub(super) fn read(folder: &Folder, name: &str) -> Option<String> {
    let text = read_capped_file(folder, name.as_ref(), false).into_text()?;
    text.strip_suffix('\n').map(str::to_owned)
}

pub(super) fn previous(folder: &Folder) -> Result<String, String> {
    // One newline explicitly records Git's default. A missing or truncated
    // file is no evidence that Git was using the default.
    read(folder, GIT_PREVIOUS).ok_or_else(|| missing(GIT_PREVIOUS))
}

pub(super) fn local(folder: &Folder) -> Result<Option<String>, String> {
    match read(folder, GIT_PREVIOUS_LOCAL).as_deref() {
        Some("unset") => Ok(None),
        record => record
            .and_then(|s| s.strip_prefix("set "))
            .filter(|value| !value.is_empty())
            .map(|value| Some(value.to_owned()))
            .ok_or_else(|| missing(GIT_PREVIOUS_LOCAL)),
    }
}

/// Both records are required for a sync of already managed hooks.
pub(super) fn provenance(common: &Path) -> Result<(Folder, String), String> {
    let folder = folder(common)?;
    let previous = previous(&folder)?;
    local(&folder)?;
    Ok((folder, previous))
}

/// Use the current paths when another tool has changed them. While Git
/// points at our wrappers, only the saved values can tell us what to use.
pub(super) fn install_paths(
    top: &Path,
    common: &Path,
) -> Result<(String, Option<String>), RunError> {
    let ours = git_hooks_dir(common);
    let is_ours = |v: &Option<String>| v.as_deref().map(Path::new) == Some(ours.as_path());
    let raw = local_config(top, common, &["--get", "core.hooksPath"])?;
    let effective = git_config_at(top, None, &["--type=path", "--get", "core.hooksPath"])?;
    if effective.as_deref() == Some("") || raw.as_deref() == Some("") {
        return Err(git_failed(EMPTY_PATH.into()).with_hint(SET_PATH));
    }
    if !is_ours(&effective) && !is_ours(&raw) {
        return Ok((effective.unwrap_or_default(), raw));
    }
    let folder = folder(common).map_err(refusal)?;
    let chain = if is_ours(&effective) {
        previous(&folder).map_err(refusal)?
    } else {
        effective.unwrap_or_default()
    };
    let restore = if is_ours(&raw) {
        local(&folder).map_err(refusal)?
    } else {
        raw
    };
    Ok((chain, restore))
}
