//! Whether a branch has an upstream, as the user's own git reads the
//! config, kept while the config files it was read from are unchanged.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::config_files::EnvOverlay;
use crate::{
    Checkout, FileStamp, WorktreeTrust, checkout_for, config, config_command, config_env,
    config_files, discover, failure, file_stamp, is_device, racy, stamps_of,
};

/// A kept [`branch_tracked`] answer: what it was read for and under, and
/// the stamps of every file it was read from.
struct KeptTracking {
    git_dir: PathBuf,
    branch: String,
    env: gix::ObjectId,
    stamps: Vec<(PathBuf, FileStamp)>,
    tracked: bool,
}

static TRACKING: Mutex<Vec<KeptTracking>> = Mutex::new(Vec::new());

/// Whether the branch `branch` (a short name) has an upstream:
/// `branch.<branch>.remote` or `branch.<branch>.merge` set in the config
/// git reads for the worktree `dir` is in, as the user's own git reads it
/// (global and system config, `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`,
/// `GIT_CONFIG_NOSYSTEM` and config given in the environment included).
/// A config git can't read is an error.
///
/// One `git config --show-origin --name-only --get-regexp` lists the
/// branch's keys, the include keys and the plain ones
/// ([`crate::hooks::listed_keys`]) with the file each is in: no value, and no
/// other subsection's name (which may hold a URL's credential). The answer is kept for this
/// process, until [`crate::fresh_reads`], while the environment and every file
/// it was read from are unchanged, along with the files git would read
/// that don't exist yet (the repository's, the global ones); a config that
/// includes another file isn't kept, nor one read from a file changed
/// too close to the read ([`crate::racy`]). A system config file that holds no
/// key isn't known to the listing, so one created later is seen only by a
/// new process.
pub fn branch_tracked(dir: &Path, branch: &str) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    let checkout = checkout_for(dir)?;
    let env = config_env(true, &EnvOverlay::default());
    let kept = TRACKING.lock().ok().and_then(|list| {
        list.iter()
            .find(|k| k.git_dir == checkout.git_dir && k.branch == branch && k.env == env)
            .filter(|k| {
                k.stamps
                    .iter()
                    .all(|(path, stamp)| file_stamp(path).as_ref() == Some(stamp))
            })
            .map(|k| k.tracked)
    });
    if let Some(tracked) = kept {
        return Ok(tracked);
    }
    let start = SystemTime::now();
    let candidates = config_files(
        dir,
        &checkout.git_dir,
        &checkout.common,
        &EnvOverlay::default(),
    );
    let before = candidates.clone().and_then(stamps_of);
    let candidates = candidates.unwrap_or_default();
    let mut command = config_command(dir);
    // Config given in the environment applies, as it does for the user's
    // own git: passed through, never scrubbed.
    for (name, value) in std::env::vars_os() {
        let n = name.to_string_lossy();
        if n == "GIT_CONFIG_COUNT"
            || n == "GIT_CONFIG_PARAMETERS"
            || n.starts_with("GIT_CONFIG_KEY_")
            || n.starts_with("GIT_CONFIG_VALUE_")
        {
            command = command.env(&name, &value);
        }
    }
    // Only the branch's own keys, the include keys and the plain ones:
    // never another subsection's name, which may hold a URL's credential.
    let escaped: String = branch
        .chars()
        .flat_map(|c| {
            let special = r"\.[]{}()*+?^$|".contains(c);
            special.then_some('\\').into_iter().chain([c])
        })
        .collect();
    let keys = crate::hooks::listed_keys(&format!(r"^branch\.{escaped}\.(remote|merge)$"));
    let out = command
        .args([
            "config",
            "--show-origin",
            "--name-only",
            "-z",
            "--get-regexp",
            &keys,
        ])
        .run(None)?;
    #[cfg(test)]
    crate::hooks::tests::READ.with(|r| r.borrow_mut().push(out.stdout.clone()));
    // 1 is "no such key"; anything else unread is an error.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(failure(format!(
            "git couldn't read the config (exit {:?})",
            out.status.code()
        )));
    }
    let wanted = [
        format!("branch.{branch}.remote"),
        format!("branch.{branch}.merge"),
    ];
    let fields: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let mut tracked = false;
    let mut keep = true;
    let mut files = Vec::new();
    for pair in fields.chunks_exact(2) {
        let (origin, key) = (pair[0], pair[1]);
        tracked |= wanted.iter().any(|w| w.as_bytes() == key);
        if key == b"include.path" || (key.starts_with(b"includeif.") && key.ends_with(b".path")) {
            keep = false;
        }
        match origin.strip_prefix(b"file:") {
            Some(path) => files.push(dir.join(std::ffi::OsStr::from_bytes(path))),
            None if origin == b"command line:" => {}
            None => keep = false,
        }
    }
    files.retain(|f| !candidates.contains(f) && !is_device(f));
    files.sort();
    files.dedup();
    if keep
        && let (Some(mut stamps), Some(more)) = (before, stamps_of(files))
        && let Ok(mut list) = TRACKING.lock()
    {
        stamps.extend(more);
        list.retain(|k| !(k.git_dir == checkout.git_dir && k.branch == branch));
        if stamps.iter().any(|(_, stamp)| racy(stamp, start)) {
            return Ok(tracked);
        }
        list.push(KeptTracking {
            git_dir: checkout.git_dir.clone(),
            branch: branch.to_owned(),
            env,
            stamps,
            tracked,
        });
    }
    Ok(tracked)
}

/// Checks tracking keys using this checkout's config and the config
/// files explicitly supplied by the caller. Includes can use the home
/// scoped by [`discover::with_include_home`]. Conditional includes and
/// config files over the repository config limit refuse the check.
/// Checkouts are resolved entirely in process.
pub fn branch_tracked_in_process(
    dir: &Path,
    branch: &str,
    config_files: &[PathBuf],
) -> io::Result<bool> {
    let snapshots = config::ReplayConfig::default();
    let checkout = replay_checkout(dir, &snapshots)?;
    let common = checkout.common.join("config");
    let own = checkout.git_dir.join("config.worktree");
    let common_listing = snapshots
        .read(&common, true)?
        .ok_or_else(|| failure("missing common config for intent replay"))?;
    let invalid = || failure("invalid extensions.worktreeConfig");
    let worktree = match config::entries(&common_listing)
        .rfind(|(key, _)| *key == b"extensions.worktreeconfig")
    {
        None => false,
        Some((_, value)) => {
            let value = value
                .map(std::str::from_utf8)
                .transpose()
                .map_err(|_| invalid())?;
            discover::boolean(value).ok_or_else(invalid)?
        }
    };
    let keys = [
        format!("branch.{branch}.remote"),
        format!("branch.{branch}.merge"),
    ];
    let mut budget = 32usize;
    let mut tracked = false;
    for (file, own_config) in config_files
        .iter()
        .map(|file| (file, false))
        .chain(std::iter::once((&common, true)))
        .chain(worktree.then_some((&own, false)))
    {
        tracked |= tracks(
            &snapshots,
            &dir.join(file),
            &keys,
            0,
            &mut budget,
            own_config,
        )?;
    }
    Ok(tracked)
}

fn replay_checkout(dir: &Path, snapshots: &config::ReplayConfig) -> io::Result<Checkout> {
    let trust = WorktreeTrust::current();
    if let Some(checkout) = crate::bound_checkout(dir, &trust).transpose()?.flatten() {
        return Ok(checkout);
    }
    let locate = |path: &Path| {
        discover::locate_for_replay(path, &trust, snapshots)
            .ok_or_else(|| failure("cannot locate checkout in process for intent replay"))?
            .map_err(failure)
    };
    let (_, checkout) = discover::check_checkout(dir, &trust, locate, |common| {
        let listing = snapshots.read(&common.join("config"), true).ok()??;
        let value = crate::snapshot_value(&listing, "core.worktree").ok()??;
        std::fs::canonicalize(common.join(value)).ok()
    })?;
    Ok(checkout)
}

fn tracks(
    snapshots: &config::ReplayConfig,
    file: &Path,
    keys: &[String; 2],
    depth: usize,
    budget: &mut usize,
    own_config: bool,
) -> io::Result<bool> {
    if depth > 10 || *budget == 0 {
        return Err(failure(
            "Git config includes exceed the tracking check's limit",
        ));
    }
    *budget -= 1;
    let Some(listing) = snapshots.read(file, own_config)? else {
        return Ok(false);
    };
    let mut tracked = false;
    for (key, value) in config::entries(&listing) {
        tracked |= keys.iter().any(|wanted| wanted.as_bytes() == key);
        if key == b"include.path" {
            let path = value
                .and_then(|v| std::str::from_utf8(v).ok())
                .and_then(|v| discover::include_path(file, v, false))
                .ok_or_else(|| failure("can't resolve a Git config include for intent replay"))?;
            tracked |= tracks(snapshots, &path, keys, depth + 1, budget, false)?;
        }
    }
    Ok(tracked)
}

/// Forgets every kept answer, for [`crate::fresh_reads`].
pub(crate) fn forget() {
    if let Ok(mut list) = TRACKING.lock() {
        list.clear();
    }
}
