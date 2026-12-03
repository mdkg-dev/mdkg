//! Which config files git reads, under which environment, and when a
//! stamp of one is too fresh to keep an answer read from it: shared by
//! the kept hooks answer and any value read with its dependencies
//! ([`crate::read_with_deps`], refwrite's committer identity), and by
//! [`crate::branch_tracked`].

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::FileStamp;

/// Variables set or removed over this process's environment for a git
/// read: what a caller that runs git under a changed environment (refwrite's
/// committer identity) reads the config files that read depends on under
/// ([`crate::read_with_deps`]). Empty, it is this process's environment.
/// No `Debug`: a value may be a path a user keeps private.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EnvOverlay {
    vars: Vec<(String, Option<OsString>)>,
}

/// Names the variables, never their values.
impl std::fmt::Debug for EnvOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.vars.iter().map(|(name, value)| {
                format!("{name}{}", if value.is_some() { "=…" } else { " unset" })
            }))
            .finish()
    }
}

impl EnvOverlay {
    /// Sets `name` to `value` for the read.
    pub fn set(mut self, name: &str, value: impl Into<OsString>) -> Self {
        self.vars.retain(|(n, _)| n != name);
        self.vars.push((name.to_owned(), Some(value.into())));
        self
    }

    /// Unsets `name` for the read.
    pub fn remove(mut self, name: &str) -> Self {
        self.vars.retain(|(n, _)| n != name);
        self.vars.push((name.to_owned(), None));
        self
    }

    /// Ignore a replacement system config and preserve an explicit
    /// `GIT_CONFIG_NOSYSTEM=1`.
    pub fn without_system_config_override(self) -> Self {
        let skip = self
            .var("GIT_CONFIG_NOSYSTEM")
            .is_some_and(|value| value == "1");
        let overlay = self.remove("GIT_CONFIG_SYSTEM");
        if skip {
            overlay.set("GIT_CONFIG_NOSYSTEM", "1")
        } else {
            overlay.remove("GIT_CONFIG_NOSYSTEM")
        }
    }

    /// `git` with this overlay's variables set and removed.
    pub fn apply(&self, mut git: crate::Git) -> crate::Git {
        for (name, value) in &self.vars {
            git = match value {
                Some(value) => git.env(name, value),
                None => git.env_remove(name),
            };
        }
        git
    }

    /// [`EnvOverlay::apply`] for a command built here.
    pub(crate) fn apply_to(&self, command: &mut std::process::Command) {
        for (name, value) in &self.vars {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
    }

    /// `name` as the read sees it: the overlay's, else this process's.
    pub(crate) fn var(&self, name: &str) -> Option<OsString> {
        match self.vars.iter().find(|(n, _)| n == name) {
            Some((_, value)) => value.clone(),
            None => std::env::var_os(name),
        }
    }

    /// This process's environment with the overlay applied.
    fn vars_os(&self) -> Vec<(OsString, OsString)> {
        let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(name, _)| !self.vars.iter().any(|(n, _)| name == n.as_str()))
            .collect();
        vars.extend(
            self.vars
                .iter()
                .filter_map(|(n, v)| Some((OsString::from(n), v.clone()?))),
        );
        vars
    }
}

/// The variables that name which config files git reads.
const FILE_VARS: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

/// A digest of the config environment a kept answer was read under: the
/// variables naming the config files ([`FILE_VARS`]), and with `given`
/// the config given in the environment too (`GIT_CONFIG_PARAMETERS`,
/// `GIT_CONFIG_COUNT`, every `GIT_CONFIG_KEY_<n>` and
/// `GIT_CONFIG_VALUE_<n>`), under `overlay`. Only the digest is kept,
/// never a value, which may hold a credential.
pub(crate) fn config_env(given: bool, overlay: &EnvOverlay) -> gix::ObjectId {
    use std::os::unix::ffi::OsStrExt as _;
    let mut vars: Vec<_> = overlay
        .vars_os()
        .into_iter()
        .filter(|(name, _)| {
            let n = name.to_string_lossy();
            FILE_VARS.contains(&n.as_ref())
                || given
                    && (n == "GIT_CONFIG_PARAMETERS"
                        || n == "GIT_CONFIG_COUNT"
                        || n.starts_with("GIT_CONFIG_KEY_")
                        || n.starts_with("GIT_CONFIG_VALUE_"))
        })
        .collect();
    vars.sort();
    let mut bytes = Vec::new();
    for (name, value) in &vars {
        for part in [name, value] {
            bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
            bytes.extend_from_slice(part.as_bytes());
        }
    }
    gix::objs::compute_hash(gix::hash::Kind::Sha256, gix::objs::Kind::Blob, &bytes)
        .unwrap_or_else(|_| gix::ObjectId::null(gix::hash::Kind::Sha256))
}

/// The config files git reads for the git folder `git_dir` (common dir
/// `common`), run in `cwd`, as the environment names them, missing ones
/// included: the repository's and the worktree's, the global ones
/// (`$GIT_CONFIG_GLOBAL`, or `~/.gitconfig` and the XDG one) and
/// `$GIT_CONFIG_SYSTEM`. git's default system config isn't named here
/// ([`crate::hooks::system_config`]); a device such as `/dev/null` is left out
/// (a hardened setup's global config reads empty, and a device's own times
/// change with every write to it). `None` when `$HOME` is set but empty or
/// relative, or `$XDG_CONFIG_HOME` is relative: git resolves those against
/// the folder it runs in, so nothing read under them is kept. Read under
/// `overlay`.
pub(crate) fn config_files(
    cwd: &Path,
    git_dir: &Path,
    common: &Path,
    overlay: &EnvOverlay,
) -> Option<Vec<PathBuf>> {
    let mut files = vec![common.join("config"), git_dir.join("config.worktree")];
    let var = |name: &str| overlay.var(name).filter(|v| !v.is_empty());
    if overlay
        .var("HOME")
        .is_some_and(|h| !Path::new(&h).is_absolute())
        || var("XDG_CONFIG_HOME").is_some_and(|x| !Path::new(&x).is_absolute())
    {
        return None;
    }
    match var("GIT_CONFIG_GLOBAL") {
        Some(global) => files.push(cwd.join(global)),
        None => {
            if let Some(home) = var("HOME") {
                files.push(PathBuf::from(&home).join(".gitconfig"));
                if var("XDG_CONFIG_HOME").is_none() {
                    files.push(PathBuf::from(home).join(".config/git/config"));
                }
            }
            if let Some(xdg) = var("XDG_CONFIG_HOME") {
                files.push(PathBuf::from(xdg).join("git/config"));
            }
        }
    }
    if let Some(system) = var("GIT_CONFIG_SYSTEM") {
        files.push(cwd.join(system));
    }
    files.retain(|p| !is_device(p));
    Some(files)
}

/// Whether `path` itself is a character device, such as `/dev/null`; a
/// link to one isn't (its stamp refuses it, so nothing read through it is
/// kept, and replacing the link is never missed).
pub(crate) fn is_device(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_char_device())
}

/// Git's racy-clean rule for a kept answer: whether the file stamped as
/// `stamp`, for a read that started at `start`, was changed too close to
/// the start for a later change to be sure to change its stamp (a
/// same-size rewrite within one timestamp tick keeps every field). Its
/// mtime or ctime is racy unless it's older than the start by the
/// timestamp's granularity: 50 ms for a timestamp with nanoseconds (a
/// filesystem's clock may lag the system's by a tick), 2 seconds for a
/// whole-second one (FAT counts in twos). A missing file isn't racy. An
/// answer with a racy stamp isn't kept, and the next read stamps again.
pub(crate) fn racy(stamp: &FileStamp, start: SystemTime) -> bool {
    let Some((_, _, _, mtime, mtime_ns, ctime, ctime_ns)) = *stamp else {
        return false;
    };
    let Ok(start) = start.duration_since(SystemTime::UNIX_EPOCH) else {
        return true;
    };
    let start_ns = i128::from(start.as_secs()) * 1_000_000_000 + i128::from(start.subsec_nanos());
    [(mtime, mtime_ns), (ctime, ctime_ns)]
        .into_iter()
        .any(|(secs, ns)| {
            if ns == 0 {
                secs + 2 > i64::try_from(start.as_secs()).unwrap_or(i64::MAX)
            } else {
                i128::from(secs) * 1_000_000_000 + i128::from(ns) + 50_000_000 >= start_ns
            }
        })
}
