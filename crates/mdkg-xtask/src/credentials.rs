//! `xtask credentials`: the credential gate (docs/design/xcheck.md §4).
//! Every file the checkout holds that git would list (tracked, and
//! untracked but not ignored) is read by mdkg-api's tree read
//! ([`mdkg_api::credentials::tree`], §4.1) with its one detector: a
//! file's bytes, or a link's text, never followed, each folder opened
//! from the one above it, from a root opened once and checked against the
//! identity the gate took first. A finding prints its path, line and
//! shape, never the text. The repository's exception list
//! ([`mdkg_api::credentials::exceptions::FILE`]) excuses the detectors'
//! own definitions and the fixtures not yet split; an entry that excuses
//! nothing in a file the gate read fails too, so the list only shrinks.
//! The read's byte limits come from the machine profile
//! ([`mdkg_api::host::credential_limits`]). The scan starts no process:
//! mdkg-git lists the files in process. The recorded corpus (mdkg-api's
//! tests/fixtures/credentials/gate-corpus.json) holds the cases it refuses
//! and passes, and its tests run each one routed to a checkout here.

use std::path::Path;

use mdkg_api::credentials::exceptions;
use mdkg_api::credentials::tree::{self, Input, Limits, Root};

/// The gate's reading of the checkout at `root` within `limits`, in
/// xcheck.md §4.1's order: the root's (device, inode), then git's listing
/// (through its own path), then the tree read, which opens the root
/// against that identity and reads the exception list before the files.
/// It gives every problem and the files listed, or the refusal that
/// stopped it.
fn problems(root: &Path, limits: &Limits) -> Result<(Vec<String>, usize), String> {
    let id = {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(root)
            .map_err(|e| format!("{}: can't be read: {e}", root.display()))?;
        (meta.dev(), meta.ino())
    };
    let listed = mdkg_git::working::files(root).map_err(|e| e.to_string())?;
    let mut files = Vec::with_capacity(listed.len());
    for path in listed {
        let rel = path
            .to_str()
            .ok_or_else(|| format!("{}: a path that isn't UTF-8", path.display()))?;
        files.push(rel.to_owned());
    }
    let scanned = tree::scan(Root { folder: root, id }, Input::Listed(&files), limits)
        .map_err(|refused| refused.0)?;
    Ok((scanned.problems, scanned.files))
}

/// The gate on the checkout at `root`, with the machine profile's limits.
pub fn check(root: &Path) -> Result<(), String> {
    check_with(root, &crate::check::var_os)
}

/// [`check`] with the machine profile `env` selects
/// (`MDKG_MACHINE_PROFILE`, `XDG_CONFIG_HOME`, `HOME`), so a test names
/// its own and never reads the operator's.
fn check_with(root: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Result<(), String> {
    let limits = mdkg_api::host::credential_limits(env)?;
    let (problems, read) = problems(root, &limits)?;
    for problem in &problems {
        eprintln!("{problem}");
    }
    if !problems.is_empty() {
        return Err(format!(
            "the credential gate failed: {} problem(s) in {} file(s) read (fixtures split a credential into fragments, `concat!`; the detectors' own files are listed in {})",
            problems.len(),
            read,
            exceptions::FILE
        ));
    }
    println!("credential gate passed: {read} files");
    Ok(())
}

#[cfg(test)]
mod tests;
